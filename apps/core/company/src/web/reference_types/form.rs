//! Modal form for `/companies/department-types` and `/companies/legal-entity-types`.
use super::{category_options, render, Draft, Kind, ModalAction, Spec};
use bilibi_database::{Error, Result};
use bilibi_ui::{
    summary_sentence, Button, ButtonVariant, ErrorSummary, Field, Form, Html, InputKind,
    RestrictedField,
};
use std::collections::HashSet;

pub(super) fn render_form(
    spec: &'static Spec,
    restricted: &HashSet<String>,
    draft: &Draft,
) -> Result<Html> {
    let field = |key: &str, label: &str| {
        let identity = if spec.kind == Kind::LegalEntityType && matches!(key, "code" | "name") {
            format!("legal_entity_types.{key}")
        } else {
            String::new()
        };
        Field::in_form(spec.form_as, key)
            .grid_field(identity)
            .id(format!("{}-{}", spec.dom_field, key.replace('_', "-")))
            .label(label)
            .value(draft.values.get(key).cloned().unwrap_or_default())
            .errors(
                draft
                    .errors
                    .iter()
                    .filter(|error| error.field == key)
                    .map(|error| summary_sentence(label, &error.message))
                    .collect(),
            )
            .attr("data-debounce", "300")
    };
    let mut summary = ErrorSummary::new(format!("{}-errors", spec.dom_form));
    for error in &draft.errors {
        let label = match error.field.as_ref() {
            "code" => "Code",
            "name" => "Label",
            "category" => "Category",
            "description" => "Description",
            "is_active" => "Active",
            _ => "",
        };
        let target = if error.field == "is_active" {
            format!("{}-active", spec.dom_field)
        } else {
            format!("{}-{}", spec.dom_field, error.field.replace('_', "-"))
        };
        summary.push(target, summary_sentence(label, &error.message));
    }
    let editing = matches!(draft.action, ModalAction::Edit { .. });
    let mut body = render(&summary)?;
    body.push(&if restricted.contains("code") {
        render(
            &RestrictedField::new(format!("{}-code", spec.dom_field), "Code")
                .grid_field("legal_entity_types.code"),
        )?
    } else {
        let mut code = field("code", "Code")
            .placeholder(spec.code_placeholder)
            .hint("Letters, digits, '_', '-' and '.', fixed once created.")
            .required();
        if let ModalAction::Edit { code: loaded, .. } = &draft.action {
            code = code.value(loaded.clone()).disabled();
        }
        render(&code)?
    });
    body.push(&render(
        &field("name", "Label")
            .hint(spec.name_placeholder)
            .required(),
    )?);
    if spec.category() {
        body.push(&render(
            &field("category", "Category")
                .kind(InputKind::Select)
                .options(category_options())
                .required(),
        )?);
    }
    body.push(&render(
        &field("description", "Description").kind(InputKind::Textarea),
    )?);
    if !editing {
        body.push(&if restricted.contains("is_active") {
            render(
                &RestrictedField::new(format!("{}-active", spec.dom_field), "Active")
                    .grid_field("legal_entity_types.is_active"),
            )?
        } else {
            render(
                &Field::in_form(spec.form_as, "is_active")
                    .grid_field(if spec.kind == Kind::LegalEntityType {
                        "legal_entity_types.is_active"
                    } else {
                        ""
                    })
                    .id(format!("{}-active", spec.dom_field))
                    .kind(InputKind::Switch)
                    .label("Active")
                    .value(
                        if draft.values.get("is_active").map(String::as_str) == Some("true") {
                            "true"
                        } else {
                            "false"
                        },
                    ),
            )?
        });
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
        body: Html::text("Save"),
        ..Button::default()
    })?);
    Form {
        id: spec.dom_form,
        event: "validate",
        change: true,
        body,
        actions,
        ..Form::default()
    }
    .submit_event_unvalidated(if editing {
        "update_reference_type"
    } else {
        "create_reference_type"
    })
    .map_err(|_| Error::Internal)
}
