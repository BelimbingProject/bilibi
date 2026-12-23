//! Modal forms for `/companies/{id}/departments` (add department and set head).
use super::{render, status_options, NoTypes, FORM, HEAD_FORM};
use crate::departments::{Department, HeadCandidate};
use crate::reference_types::DepartmentType;
use crate::FieldError;
use bilibi_database::{Error, Result};
use bilibi_ui::{
    summary_sentence, Attrs, Button, ButtonVariant, Choice, Combobox, EmptyState, ErrorSummary,
    Field, Form, Html, InputKind, RestrictedField,
};
use std::collections::HashMap;

pub(super) struct AddFormState<'a> {
    pub values: &'a HashMap<String, String>,
    pub errors: &'a [FieldError],
    pub types: &'a [DepartmentType],
    pub no_types: Option<NoTypes>,
    pub status_restricted: bool,
    pub can_add_types: bool,
    pub can_activate_types: bool,
}

pub(super) fn add_department(state: AddFormState<'_>) -> Result<Html> {
    if state.types.is_empty() {
        let (empty, action) = match state.no_types.unwrap_or(NoTypes::NoneExist) {
            NoTypes::NoneExist => (
                EmptyState::missing(
                    "No department types yet",
                    "Add a department type first, then add the department.",
                ),
                state
                    .can_add_types
                    .then_some(("/companies/department-types?new=1", "Add a department type")),
            ),
            NoTypes::NoneActive => (
                EmptyState::missing(
                    "No active department types",
                    "Department types exist, but none is active. Activate one in Department Types, then add the department.",
                ),
                if state.can_activate_types {
                    Some(("/companies/department-types", "Open Department Types"))
                } else if state.can_add_types {
                    Some(("/companies/department-types?new=1", "Add a department type"))
                } else {
                    None
                },
            ),
            NoTypes::AllUsed => (
                EmptyState::missing(
                    "No department types left",
                    "Every active department type is already in this company. Add a new type to add another department.",
                ),
                state
                    .can_add_types
                    .then_some(("/companies/department-types?new=1", "Add a department type")),
            ),
        };
        let mut body = render(&if let Some((href, label)) = action {
            empty.action(render(&Button {
                id: "department-types-link",
                href,
                body: Html::text(label),
                ..Button::default()
            })?)
        } else {
            empty
        })?;
        body.push(&render(&Form {
            id: "department-empty-actions",
            event: "close_modal",
            actions: render(&Button {
                button_type: "button",
                event: "close_modal",
                body: Html::text("Cancel"),
                ..Button::default()
            })?,
            ..Form::default()
        })?);
        return Ok(body);
    }
    let errors_for = |key: &str| {
        state
            .errors
            .iter()
            .filter(|error| error.field == key)
            .map(|error| error.message.clone())
            .collect::<Vec<_>>()
    };
    let mut summary = ErrorSummary::new("department-form-errors");
    for error in state.errors {
        let (id, label) = match error.field.as_ref() {
            "department_type_id" => ("department-type-id", "Department type"),
            "status" => ("department-status", "Initial status"),
            _ => ("department-form", ""),
        };
        summary.push(id, summary_sentence(label, &error.message));
    }
    let type_attrs = Attrs {
        required: true,
        ..Attrs::default()
    };
    let mut body = render(&summary)?;
    body.push(&render(
        &Combobox::new("department-type-id", format!("{FORM}[department_type_id]"))
            .label("Department type")
            .placeholder("Select a department type…")
            .value(
                state
                    .values
                    .get("department_type_id")
                    .cloned()
                    .unwrap_or_default(),
            )
            .options(
                state
                    .types
                    .iter()
                    .map(|dt| Choice::new(&dt.name, dt.id.to_string()).detail(&dt.code))
                    .collect(),
            )
            .attrs(type_attrs)
            .errors(errors_for("department_type_id")),
    )?);
    body.push(&if state.status_restricted {
        render(
            &RestrictedField::new("department-status", "Initial status")
                .grid_field("departments.status"),
        )?
    } else {
        render(
            &Field::in_form(FORM, "status")
                .id("department-status")
                .kind(InputKind::Select)
                .label("Initial status")
                .grid_field("departments.status")
                .value(state.values.get("status").cloned().unwrap_or_default())
                .options(status_options())
                .errors(errors_for("status"))
                .required(),
        )?
    });
    let mut actions = render(&Button {
        button_type: "button",
        event: "close_modal",
        body: Html::text("Cancel"),
        ..Button::default()
    })?;
    actions.push(&render(&Button {
        button_type: "submit",
        variant: ButtonVariant::Primary,
        working: "Adding…",
        body: Html::text("Add department"),
        ..Button::default()
    })?);
    Form {
        id: "department-form",
        event: "validate",
        change: true,
        body,
        actions,
        ..Form::default()
    }
    .submit_event_unvalidated("create_department")
    .map_err(|_| Error::Internal)
}

pub(super) fn head(department: &Department, options: &[HeadCandidate]) -> Result<Html> {
    let mut field = Combobox::new("department-head-id", format!("{HEAD_FORM}[head_id]"))
        .label("Department head")
        .placeholder("No department head")
        .value(
            department
                .head_affiliation_id
                .map(|id| id.to_string())
                .unwrap_or_default(),
        )
        .options(
            options
                .iter()
                .map(|candidate| {
                    Choice::new(&candidate.label, candidate.affiliation_id.to_string())
                })
                .collect(),
        );
    if options.is_empty() {
        field = field.hint("Add people to this company before choosing a head.");
    }
    let mut actions = render(&Button {
        button_type: "button",
        event: "close_modal",
        body: Html::text("Cancel"),
        ..Button::default()
    })?;
    actions.push(&render(&Button {
        button_type: "submit",
        variant: ButtonVariant::Primary,
        working: "Saving…",
        body: Html::text("Save head"),
        ..Button::default()
    })?);
    render(&Form {
        id: "department-head-form",
        event: "save_head",
        body: render(&field)?,
        actions,
        ..Form::default()
    })
}
