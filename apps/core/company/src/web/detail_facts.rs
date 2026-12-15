//! Contributed, custom and scalar fact builders for the Company Overview tab.
use super::fields;
use super::views::{
    custom_picker, reference_pill, render, CustomPickers, MutedValue, CUSTOM_REFERENCE_SEARCH,
};
use crate::Company;
use askama::Template;
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::*;
use serde_json::Value;
use std::collections::HashMap;
use tokio_postgres::GenericClient;

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::cluster(parts=parts) %}{% endcall %}"#,
    ext = "html"
)]
pub(super) struct Cluster<'a> {
    pub parts: &'a [Html],
}

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::stack(parts=parts, wide=false) %}{% endcall %}"#,
    ext = "html"
)]
struct CompactStack<'a> {
    parts: &'a [Html],
}

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::removable(label=label, button=button) %}{% endcall %}"#,
    ext = "html"
)]
struct RemovableItem<'a> {
    label: &'a str,
    button: Html,
}

pub(super) fn restricted(id: &str) -> Result<Html> {
    render(&Restricted::new(id))
}

pub(super) fn text_fact(
    words: &bilibi_grid::RecordWords,
    company: &Company,
    name: &str,
    value: &str,
    editable: bool,
    masked: bool,
    status: CommitStatus,
) -> Result<Html> {
    let id = format!("company-{}", name.replace('_', "-"));
    if masked {
        return restricted(&id);
    }
    let input_type = match name {
        "email" => "email",
        "phone" => "tel",
        _ => "text",
    };
    let mut field = InlineField::new(
        id,
        name,
        format!("Edit {}", words.get(&fields::get(name))),
        value,
    )
    .version(company.version)
    .status(status)
    .input_type(input_type);
    field.id_value = company.id.to_string();
    field.editable = editable;
    field.class = match name {
        "name" => "font-semibold",
        "code" => "font-mono",
        _ => "",
    }
    .into();
    if !["name", "code"].contains(&name) {
        field.allow_empty = true;
    }
    render(&InlineEdit { field })
}

#[derive(Clone, Copy)]
pub(super) struct FactContext<'a> {
    pub company: &'a Company,
    pub masked: &'a std::collections::HashSet<String>,
    pub editable: bool,
    pub workspace: bool,
    pub display: &'a bilibi_datetime::DisplayContext,
    pub statuses: &'a CommitStates,
}

pub(super) async fn contributed_facts<'a>(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    ctx: &FactContext<'_>,
    picklists: &bilibi_picklists::PickLists,
    words: &'a bilibi_grid::RecordWords,
) -> Result<Vec<Fact<'a>>> {
    let FactContext {
        company,
        masked,
        editable,
        display,
        statuses,
        ..
    } = *ctx;
    let id = company.id;
    let contributed = crate::field_contributions::read(client, scope, &[id]).await?;
    let contributed = contributed.get(&id).cloned().unwrap_or_default();
    let mut facts = Vec::new();
    for (_, definition) in crate::field_contributions::definitions().map_err(|_| Error::Internal)? {
        let value = contributed
            .get(definition.id)
            .and_then(Value::as_str)
            .unwrap_or_default();
        let id_attr = format!("company-{}", definition.id.replace('_', "-"));
        let value_html = if masked.contains(definition.id) {
            restricted(&id_attr)?
        } else if let crate::CompanyFieldKind::Choice { picklist } = definition.kind {
            let label = if value.is_empty() {
                None
            } else {
                picklists.label(client, scope, picklist, value).await?
            };
            let display_text = label
                .map(|label| {
                    if label.retired {
                        format!("{} (retired)", label.text)
                    } else {
                        label.text
                    }
                })
                .unwrap_or_else(|| "—".into());
            let mut field = InlineField::new(
                id_attr,
                definition.id,
                format!("Edit {}", words.field(definition.id, definition.label)),
                value,
            )
            .version(company.version)
            .allow_empty()
            .status(statuses.get(definition.id));
            field.save_event = "save_contributed_field".into();
            field.id_value = id.to_string();
            field.editable = editable;
            let editor = Combobox::new(format!("{}-input", definition.id), definition.id)
                .value(value)
                .options(picklists.choices(client, scope, picklist, None).await?)
                .wrapper_class("mb-0");
            render(&InlineChoice {
                field,
                display: Html::text(&display_text),
                editor: render(&editor)?,
            })?
        } else {
            let (input_type, display_value) = match definition.kind {
                crate::CompanyFieldKind::Text { .. } => ("text", None),
                crate::CompanyFieldKind::Date => (
                    "date",
                    (!value.is_empty()).then(|| {
                        value
                            .parse::<jiff::civil::Date>()
                            .ok()
                            .map(|date| display.render_date(date))
                            .unwrap_or_else(|| value.to_owned())
                    }),
                ),
                crate::CompanyFieldKind::Choice { .. } => unreachable!("handled above"),
            };
            let mut field = InlineField::new(
                id_attr,
                definition.id,
                format!("Edit {}", words.field(definition.id, definition.label)),
                value,
            )
            .version(company.version)
            .allow_empty()
            .status(statuses.get(definition.id))
            .input_type(input_type);
            field.save_event = "save_contributed_field".into();
            if let Some(display_value) = display_value {
                field = field.display_value(display_value);
            }
            field.id_value = id.to_string();
            field.editable = editable;
            render(&InlineEdit { field })?
        };
        facts.push(Fact {
            title: words.field(definition.id, definition.label),
            id: definition.id,
            value: value_html,
        });
    }
    Ok(facts)
}

pub(super) async fn custom_facts<'a>(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    ctx: &FactContext<'_>,
    custom_defs: &'a [bilibi_custom_fields::Definition],
    held: &serde_json::Map<String, Value>,
    named: &HashMap<bilibi_records::Reference, bilibi_records::Resolved>,
    custom: &CustomPickers,
) -> Result<Vec<Fact<'a>>> {
    let FactContext {
        company,
        editable,
        workspace,
        display,
        statuses,
        ..
    } = *ctx;
    let id = company.id;
    let custom_fields = crate::field_contributions::custom_fields().map_err(|_| Error::Internal)?;
    let mut facts = Vec::new();
    for definition in custom_defs {
        let name = crate::field_contributions::custom_name(&definition.key);
        let stored = held.get(&definition.key);
        let parent = definition
            .parent_field
            .as_deref()
            .and_then(|key| held.get(key))
            .and_then(Value::as_str);
        let value = stored.and_then(Value::as_str).unwrap_or_default();
        let id_attr = format!("company-{}", name.replace('_', "-"));
        if definition.kind == bilibi_custom_fields::Kind::Reference {
            let pill = reference_pill(named, definition, Some(value), &id_attr, workspace)?;
            let value_html = if editable {
                let errors = match statuses.get(&name) {
                    CommitStatus::Error(message) => vec![message],
                    _ => Vec::new(),
                };
                let target = definition.target.as_deref().ok_or(Error::Internal)?;
                let selected = pill.map(|pill| (format!("{target}:{value}"), pill));
                let mut picker = render(&Form {
                    id: &format!("{id_attr}-form"),
                    event: CUSTOM_REFERENCE_SEARCH,
                    change: true,
                    body: custom_picker(custom, definition, &name, selected, errors, true)?,
                    ..Form::default()
                })?;
                picker.push(&render(&CommitOutcome::saved(
                    format!("{id_attr}-status"),
                    statuses.get(&name),
                ))?);
                picker
            } else {
                match pill {
                    Some(pill) => render(&pill)?,
                    None => render(&MutedValue { text: "—" })?,
                }
            };
            facts.push(Fact {
                title: &definition.label,
                id: "",
                value: value_html,
            });
            continue;
        }
        let codes = bilibi_custom_fields::codes_of(stored);
        let inline_value = if definition.kind == bilibi_custom_fields::Kind::Choices {
            codes.join(",")
        } else {
            value.to_owned()
        };
        let mut field = InlineField::new(
            id_attr,
            name.clone(),
            format!("Edit {}", definition.label),
            inline_value,
        )
        .version(company.version)
        .allow_empty()
        .status(statuses.get(&name));
        field.save_event = "save_custom_field".into();
        field.id_value = id.to_string();
        field.editable = editable;
        if let Some(help) = &definition.help {
            field.hint = help.clone();
        }
        let value_html = match definition.kind {
            bilibi_custom_fields::Kind::Choice => {
                let display_text = custom_fields
                    .choice_text(client, scope, definition, stored)
                    .await?;
                let editor = Combobox::new(format!("{name}-input"), &name)
                    .value(value)
                    .options(
                        custom_fields
                            .choice_options(client, scope, definition, &[value], parent)
                            .await?,
                    )
                    .wrapper_class("mb-0");
                render(&InlineChoice {
                    field,
                    display: Html::text(if display_text.is_empty() {
                        "—"
                    } else {
                        &display_text
                    }),
                    editor: render(&editor)?,
                })?
            }
            bilibi_custom_fields::Kind::Choices => {
                let display_text = custom_fields
                    .choice_text(client, scope, definition, stored)
                    .await?;
                let editor = MultiSelect::new(format!("{name}-input"), &name)
                    .label(&definition.label)
                    .in_fact()
                    .options(
                        custom_fields
                            .choice_options(client, scope, definition, &codes, parent)
                            .await?,
                    )
                    .values(codes.iter().map(|code| (*code).to_owned()).collect())
                    .wrapper_class("mb-0");
                render(&InlineChoice {
                    field,
                    display: Html::text(if display_text.is_empty() {
                        "—"
                    } else {
                        &display_text
                    }),
                    editor: render(&editor)?,
                })?
            }
            bilibi_custom_fields::Kind::Date => {
                field = field.input_type("date");
                if let Ok(date) = value.parse::<jiff::civil::Date>() {
                    field = field.display_value(display.render_date(date));
                }
                render(&InlineEdit { field })?
            }
            bilibi_custom_fields::Kind::LongText => render(&InlineLongText { field, rows: 5 })?,
            bilibi_custom_fields::Kind::Boolean => {
                let editor = Field::named(&name)
                    .id(format!("{name}-input"))
                    .label(&definition.label)
                    .value(value)
                    .kind(InputKind::Switch);
                render(&InlineChoice {
                    field,
                    display: Html::text(match value {
                        "true" => "Yes",
                        "false" => "No",
                        _ => "—",
                    }),
                    editor: render(&editor)?,
                })?
            }
            bilibi_custom_fields::Kind::Email => render(&InlineEdit {
                field: field.input_type("email"),
            })?,
            bilibi_custom_fields::Kind::Phone => render(&InlineEdit {
                field: field.input_type("tel"),
            })?,
            bilibi_custom_fields::Kind::Link => render(&InlineEdit {
                field: field.input_type("url"),
            })?,
            bilibi_custom_fields::Kind::Number => render(&InlineEdit {
                field: field.input_type("text"),
            })?,
            bilibi_custom_fields::Kind::Text => render(&InlineEdit { field })?,
            bilibi_custom_fields::Kind::Reference => unreachable!("handled above"),
        };
        facts.push(Fact {
            title: &definition.label,
            id: "",
            value: value_html,
        });
    }
    Ok(facts)
}

pub(super) fn activities_fact<'a>(
    company: &Company,
    words: &'a bilibi_grid::RecordWords,
    value: Option<Value>,
    editable: bool,
    status: CommitStatus,
) -> Result<Fact<'a>> {
    if value.as_ref().is_none_or(Value::is_array) {
        let activities = value
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        let mut parts = Vec::new();
        for (index, activity) in activities.iter().enumerate() {
            let remove_label = format!("Remove {activity}");
            let index_str = index.to_string();
            let button = if editable {
                render(&IconButton {
                    context: IconContext::Inline,
                    kind: IconKind::Danger,
                    event: "request_remove_activity",
                    name: "index",
                    value: &index_str,
                    ..IconButton::new("close", &remove_label)
                })?
            } else {
                Html::EMPTY
            };
            parts.push(render(&RemovableItem {
                label: activity,
                button,
            })?);
        }
        let value_html = if editable {
            let mut field = InlineField::new(
                "company-new-activity",
                "scope_activities",
                format!("Add {}", words.get(&fields::ACTIVITIES)),
                "",
            )
            .version(company.version)
            .status(status)
            .placeholder("Add business activity");
            field.id_value = company.id.to_string();
            field.save_event = "add_activity".into();
            field.editable = true;
            let editor = render(&InlineEdit { field })?;
            if parts.is_empty() {
                editor
            } else {
                let rows = [render(&Cluster { parts: &parts })?, editor];
                render(&CompactStack { parts: &rows })?
            }
        } else if parts.is_empty() {
            render(&MutedValue { text: "—" })?
        } else {
            render(&Cluster { parts: &parts })?
        };
        return Ok(Fact {
            title: words.get(&fields::ACTIVITIES),
            id: "scope-activities-section",
            value: value_html,
        });
    }
    let mut field = InlineField::new(
        "company-scope_activities",
        "scope_activities",
        format!("Edit {}", words.get(&fields::ACTIVITIES)),
        value
            .map(|v| serde_json::to_string_pretty(&v).unwrap_or_default())
            .unwrap_or_default(),
    )
    .version(company.version)
    .allow_empty()
    .status(status);
    field.id_value = company.id.to_string();
    field.save_event = "save_structured_field".into();
    field.editable = editable;
    if editable {
        field.hint = "JSON object. Click outside to save, or press Escape to cancel.".into();
    }
    field.class = "font-mono text-xs".into();
    field.input_class = "font-mono text-xs".into();
    Ok(Fact {
        title: words.get(&fields::ACTIVITIES),
        id: "scope-activities-section",
        value: render(&InlineLongText { field, rows: 5 })?,
    })
}
