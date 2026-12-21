//! Unlinked-staff Desks card and in-place `Add desk` modal for `/users/{id}`.
//! Routes through the existing `core.user.desk.set` contract (`user_id`), which
//! checks authorization and provisions a fresh Person inside the same audited
//! transaction.
use super::{render, Flash};
use crate::{
    contributions::{DESK_MANAGE, UPDATE},
    desks::manageable_operating_companies,
    web::Pages,
};
use askama::Template;
use bilibi_agent_api::{page::Call, Error as ContractError};
use bilibi_company::OperatingCompany;
use bilibi_database::{Db, Error, Result};
use bilibi_party_ids::PersonId;
use bilibi_security::Scope;
use bilibi_ui::{
    params, Button, ButtonVariant, Card, Choice, Combobox, CreateButton, EmptyState, Form, Html,
    Modal, NoticeKind, PanelNotice, SectionHeading,
};
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

#[derive(Template)]
#[template(
    source = r#"<div id="user-desks-slot" data-live-ignore><div id="user-desks"></div></div>"#,
    ext = "html"
)]
pub(super) struct DeskAnchor;

#[derive(Default)]
pub(super) struct FirstDeskModal {
    pub company: Option<i64>,
    pub company_missing: bool,
    pub error: Option<String>,
}

pub(super) struct UnlinkedDeskState {
    pub can_view: bool,
    pub can_give_desk: bool,
    pub can_link_contact: bool,
    pub no_operating_companies: bool,
    pub can_list_companies: bool,
    pub manageable: Vec<OperatingCompany>,
}

pub(super) async fn load_unlinked_state(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    user_id: i64,
    can_edit: bool,
    has_persons: bool,
) -> Result<UnlinkedDeskState> {
    let can_view = bilibi_authz::holds_proof(client, scope, bilibi_company::VIEW).await?;
    let may_seat_unlinked = scope.impersonator().is_none()
        && bilibi_authz::holds_proof(client, scope, DESK_MANAGE).await?
        && bilibi_authz::holds_proof(client, scope, UPDATE).await?
        && (scope.user() == user_id
            || !bilibi_authz::holds_owner_authority(client, scope, user_id).await?);
    let manageable = if may_seat_unlinked {
        manageable_operating_companies(client, scope).await?
    } else {
        Vec::new()
    };
    let can_give_desk = may_seat_unlinked && !manageable.is_empty();
    let no_operating_companies = may_seat_unlinked && manageable.is_empty();
    let can_list_companies = if no_operating_companies {
        bilibi_authz::holds_proof(client, scope, bilibi_company::LIST).await?
    } else {
        false
    };
    Ok(UnlinkedDeskState {
        can_view,
        can_give_desk,
        can_link_contact: can_edit && has_persons,
        no_operating_companies,
        can_list_companies,
        manageable,
    })
}

pub(super) fn render_unlinked_card(state: &UnlinkedDeskState) -> Result<Html> {
    if !state.can_view && !state.can_give_desk {
        return Ok(Html::EMPTY);
    }
    let actions = if state.can_give_desk {
        render(&CreateButton {
            id: "user-open-add-desk",
            noun: "Desk",
            event: "open_add_desk",
            button_type: "button",
            ..CreateButton::default()
        })?
    } else {
        Html::EMPTY
    };
    let mut body = render(&SectionHeading {
        id: "user-desks-heading",
        title: "Desks",
        count: Some(0),
        description: "Which companies can this person access?",
        actions,
        ..SectionHeading::default()
    })?;
    let mut empty = if state.can_give_desk {
        EmptyState::missing(
            "No desks yet.",
            "Add a desk to create a contact record and let this account work in a company.",
        )
    } else if state.no_operating_companies {
        EmptyState::missing(
            "No desks yet.",
            "No operating company is available for a desk yet.",
        )
    } else if state.can_link_contact {
        EmptyState::missing(
            "No desks yet.",
            "Link a contact in User Details above, or ask a desk manager to assign a desk.",
        )
    } else {
        EmptyState::missing(
            "No desks yet.",
            "This account has no linked contact or desk yet. Ask an administrator to assign a desk.",
        )
    }
    .id("user-desks-empty");
    if state.no_operating_companies && state.can_list_companies {
        empty = empty.action(render(&Button {
            id: "user-desks-open-companies",
            href: "/companies",
            body: Html::text("Open companies"),
            ..Button::default()
        })?);
    }
    body.push(&render(&empty)?);
    render(&Card {
        id: "user-desks-card",
        role: "region",
        labelledby: "user-desks-heading",
        body,
        ..Card::default()
    })
}

pub(super) async fn render_first_desk_modal(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    modal: &FirstDeskModal,
    manageable: &[OperatingCompany],
) -> Result<Html> {
    let mut body = Html::EMPTY;
    if let Some(error) = &modal.error {
        body.push(&render(&PanelNotice {
            id: "user-add-desk-notice",
            kind: NoticeKind::Error,
            dismiss_event: "clear_add_desk_error",
            class: "mb-2",
            body: Html::text(error),
        })?);
    }
    let suggested = match modal.company {
        Some(id) => Some(id),
        None if modal.company_missing => None,
        None => {
            let current = scope
                .current_company()
                .map(|id| id.get())
                .filter(|id| manageable.iter().any(|c| c.id == *id));
            match current {
                Some(id) => Some(id),
                None => bilibi_company::primary_company(client, scope.tenant())
                    .await?
                    .map(|company| company.id.get())
                    .filter(|id| manageable.iter().any(|c| c.id == *id))
                    .or_else(|| (manageable.len() == 1).then(|| manageable[0].id)),
            }
        }
    };
    let mut company = Combobox::new("user-add-desk-company", "company_id")
        .label("Company")
        .placeholder("Choose a company")
        .errors(if modal.company_missing {
            vec!["Choose a company for the desk.".into()]
        } else {
            Vec::new()
        })
        .options(
            manageable
                .iter()
                .map(|c| Choice::new(&c.name, c.id.to_string()).detail(&c.code))
                .collect(),
        );
    if let Some(id) = suggested {
        company = company.value(id.to_string());
    }
    let mut actions = render(&Button {
        id: "user-add-desk-cancel",
        event: "close_add_desk",
        button_type: "button",
        body: Html::text("Cancel"),
        ..Button::default()
    })?;
    actions.push(&render(&Button {
        id: "user-add-desk-submit",
        button_type: "submit",
        variant: ButtonVariant::Primary,
        working: "Adding…",
        body: Html::text("Add desk"),
        ..Button::default()
    })?);
    body.push(&render(&Form {
        id: "user-add-desk-form",
        event: "assign_first_desk",
        body: render(&company)?,
        actions,
        ..Form::default()
    })?);
    render(&Modal {
        id: "user-add-desk-dialog",
        title: "Add desk",
        description: "Assign a desk in an operating company and create a contact record.",
        cancel_event: "close_add_desk",
        close_icon: true,
        body,
        ..Modal::default()
    })
}

pub(super) async fn render_desk_section(
    db: &Db,
    scope: &Scope,
    user_id: i64,
    person: Option<PersonId>,
    can_edit: bool,
    has_persons: bool,
    pending_open: bool,
    desk_person: &mut Option<PersonId>,
    add_desk: &mut Option<FirstDeskModal>,
) -> Result<(Html, Html)> {
    let client = db.get().await?;
    if person.is_some() {
        *add_desk = None;
        *desk_person = if bilibi_authz::holds(&**client, scope, bilibi_company::VIEW).await? {
            person
        } else {
            None
        };
        let html = if desk_person.is_some() {
            Html::render(&DeskAnchor).map_err(|_| Error::Internal)?
        } else {
            Html::EMPTY
        };
        return Ok((html, Html::EMPTY));
    }
    *desk_person = None;
    let unlinked = load_unlinked_state(&**client, scope, user_id, can_edit, has_persons).await?;
    if !unlinked.can_give_desk {
        *add_desk = None;
    }
    let links = render_unlinked_card(&unlinked)?;
    let modal_html = match (pending_open, add_desk.as_ref()) {
        (false, Some(modal)) => {
            render_first_desk_modal(&**client, scope, modal, &unlinked.manageable).await?
        }
        _ => Html::EMPTY,
    };
    Ok((links, modal_html))
}

pub(super) async fn submit_first_desk(
    pages: &Pages,
    db: &mut Db,
    scope: &Scope,
    credential: &str,
    user_id: i64,
    value: &Value,
    modal: &mut Option<FirstDeskModal>,
    flash: &mut Flash,
) -> Result<()> {
    let state = modal.as_mut().ok_or(Error::Invalid)?;
    state.company = params::positive_id(value["company_id"].as_str());
    state.company_missing = state.company.is_none();
    let Some(company) = state.company else {
        return Ok(());
    };
    let call = Call {
        scope,
        credential,
        service: "core/user.pages",
        event: "assign_first_desk",
        contract: "core.user.desk.set",
    };
    match pages
        .contracts
        .submit(
            db,
            &call,
            json!({"company_id": company, "user_id": user_id, "assigned": true}),
        )
        .await
    {
        Ok(_) => {
            *modal = None;
            flash.success("Desk assigned.");
            Ok(())
        }
        Err(ContractError::Backend(
            error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
        )) => Err(error),
        Err(error) => {
            state.error = Some(refusal(error));
            Ok(())
        }
    }
}

fn refusal(error: ContractError) -> String {
    match error {
        ContractError::Forbidden | ContractError::Backend(Error::Forbidden) => {
            "You do not have permission to assign desks.".into()
        }
        ContractError::NotFound | ContractError::Backend(Error::NotFound) => {
            "That record is no longer available. Reload the page and try again.".into()
        }
        ContractError::Backend(error) => error.to_string(),
        _ => "The change could not be made.".into(),
    }
}
