//! Modal forms for relationship roles and company relationship links.
use super::{errors_for, link_fields, render, LinkModal, RoleModal, PARTY_FORM};
use crate::FieldError;
use bilibi_database::{Error, Result};
use bilibi_records::Records;
use bilibi_ui::{
    summary_sentence, Attrs, Button, ButtonVariant, Choice, Combobox, ErrorSummary, Field,
    FlashMap, Form, Html, InputKind, Modal, RadioGroup, RecordPicker,
};

fn field_label(field: &str) -> &'static str {
    match field {
        "code" => "Code",
        "name" => "Label",
        "inverse_name" => "Inverse label",
        "target" => "Related party",
        "role_id" => "Relationship role",
        "effective_from" => "Effective from",
        "effective_to" => "Effective to",
        _ => "",
    }
}

fn error_summary(id: &str, prefix: &str, errors: &[FieldError]) -> Result<Html> {
    let mut summary = ErrorSummary::new(id);
    for error in errors {
        let target = if error.field == "target" {
            "relationship-party".to_owned()
        } else {
            format!("{prefix}-{}", error.field.replace('_', "-"))
        };
        summary.push(
            target,
            summary_sentence(field_label(&error.field), &error.message),
        );
    }
    render(&summary)
}

fn modal_actions(save_disabled: bool) -> Result<Html> {
    let mut actions = render(&Button {
        id: "relationship-form-cancel",
        event: "close_modal",
        button_type: "button",
        body: Html::text("Cancel"),
        ..Button::default()
    })?;
    actions.push(&render(&Button {
        id: "relationship-form-save",
        button_type: "submit",
        variant: ButtonVariant::Primary,
        working: "Saving…",
        disabled: save_disabled,
        body: Html::text("Save"),
        ..Button::default()
    })?);
    Ok(actions)
}

pub(super) fn role_modal(flash: FlashMap<'_>, modal: &RoleModal) -> Result<Html> {
    let value = |key: &str| modal.values.get(key).cloned().unwrap_or_default();
    let mut body = error_summary(
        "relationship-role-errors",
        "relationship-role",
        &modal.errors,
    )?;
    let mut code = Field::named("code")
        .id("relationship-role-code")
        .label("Code")
        .placeholder("e.g. vendor, reseller")
        .hint("Lowercase letters, digits, '_', '-' and '.', fixed once created.")
        .errors(errors_for(&modal.errors, "code"))
        .required();
    code = match &modal.editing {
        Some(role) => code.value(&role.code).disabled(),
        None => code.value(value("code")),
    };
    body.push(&render(&code)?);
    for (key, label, placeholder, hint) in [
        (
            "name",
            "Label",
            "e.g. Vendor",
            "What the related party is to this company.",
        ),
        (
            "inverse_name",
            "Inverse label",
            "e.g. Customer",
            "What this company is to the related party.",
        ),
    ] {
        body.push(&render(
            &Field::named(key)
                .id(format!("relationship-role-{}", key.replace('_', "-")))
                .label(label)
                .placeholder(placeholder)
                .hint(hint)
                .value(match &modal.editing {
                    Some(role) if !modal.values.contains_key(key) => {
                        if key == "name" {
                            role.name.clone()
                        } else {
                            role.inverse_name.clone()
                        }
                    }
                    _ => value(key),
                })
                .attr("maxlength", "160")
                .errors(errors_for(&modal.errors, key))
                .required(),
        )?);
    }
    let form = Form {
        id: "relationship-role-form",
        event: "save_role",
        body,
        actions: modal_actions(false)?,
        ..Form::default()
    }
    .submit_event_unvalidated("")
    .map_err(|_| Error::Internal)?;
    let (title, description) = match &modal.editing {
        Some(_) => (
            "Edit relationship role",
            "Renaming keeps the code and existing relationships.",
        ),
        None => (
            "New relationship role",
            "Add a way a company can relate to another company or a person.",
        ),
    };
    render(&Modal {
        id: "relationship-role-modal",
        title,
        description,
        cancel_event: "close_modal",
        flash: Some(flash),
        body: form,
        ..Modal::default()
    })
}

pub(super) fn link_modal(
    records: &Records,
    flash: FlashMap<'_>,
    company: &str,
    modal: &LinkModal,
) -> Result<Html> {
    let value = |key: &str| modal.values.get(key).cloned().unwrap_or_default();
    let mut body = error_summary("relationship-form-errors", "relationship", &modal.errors)?;
    let mut save_disabled = false;
    if modal.editing.is_none() {
        let kind = if value("target_kind") == "person" {
            "person"
        } else {
            "organisation"
        };
        body.push(&render(
            &RadioGroup::new(
                "relationship-target-kind",
                "target_kind",
                vec![
                    Choice::new("Company", "organisation"),
                    Choice::new("Person", "person"),
                ],
            )
            .label("Related to")
            .value(kind),
        )?);
        let selected = modal.chosen.as_ref().map(|chosen| {
            (
                format!("{}:{}", chosen.reference.kind, chosen.id),
                chosen.pill("relationship-party-pill", false),
            )
        });
        body.push(&render(&RecordPicker::new(
            "relationship-party",
            PARTY_FORM,
            "party",
            if kind == "person" {
                "Related person"
            } else {
                "Related company"
            },
            &modal.query,
            &records.picker_hits(&modal.hits),
            selected
                .as_ref()
                .map(|(value, pill)| (value.as_str(), pill.clone())),
            ("pick_party", "clear_party"),
            errors_for(&modal.errors, "target"),
        ))?);
        save_disabled = modal.roles.is_empty();
        let role_attrs = Attrs {
            required: true,
            ..Attrs::default()
        };
        body.push(&render(
            &Combobox::new("relationship-role-id", "role_id")
                .label("Relationship role")
                .placeholder("Select relationship role…")
                .hint("What the related party is to this company.")
                .options(modal.roles.clone())
                .value(value("role_id"))
                .attrs(role_attrs)
                .errors(errors_for(&modal.errors, "role_id")),
        )?);
    }
    for key in [link_fields::EFFECTIVE_FROM.id, link_fields::EFFECTIVE_TO.id] {
        let label = link_fields::get(key).label;
        if modal.ending && key == "effective_from" {
            continue;
        }
        body.push(&render(
            &Field::named(key)
                .id(format!("relationship-{}", key.replace('_', "-")))
                .kind(InputKind::Date)
                .label(label)
                .value(value(key))
                .errors(errors_for(&modal.errors, key)),
        )?);
    }
    let form = Form {
        id: "relationship-form",
        event: "validate",
        change: true,
        body,
        actions: modal_actions(save_disabled)?,
        ..Form::default()
    }
    .submit_event_unvalidated("save_relationship")
    .map_err(|_| Error::Internal)?;
    let (title, description) = match &modal.editing {
        Some(entry) if modal.ending => (
            "End relationship".to_owned(),
            format!(
                "The relationship with {} ends on the chosen date, inclusive; its history is kept.",
                entry.other_name
            ),
        ),
        Some(entry) => (
            "Edit relationship dates".to_owned(),
            format!(
                "Change the dates of the relationship with {}.",
                entry.other_name
            ),
        ),
        None => (
            "Add relationship".to_owned(),
            format!("Link {company} to another company or a person."),
        ),
    };
    render(&Modal {
        id: "relationship-modal",
        title: &title,
        description: &description,
        cancel_event: "close_modal",
        flash: Some(flash),
        body: form,
        ..Modal::default()
    })
}
