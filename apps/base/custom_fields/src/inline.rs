//! Read-first custom fields for a record. The owner supplies the fields this
//! reader may see and handles the save through its own operation contract.
use crate::{codes_of, CustomFields, Definition, Kind};
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    Combobox, CommitStates, Fact, Field, Html, InlineChoice, InlineEdit, InlineField,
    InlineLongText, InputKind, MultiSelect,
};
use serde_json::{Map, Value};
use tokio_postgres::GenericClient;

pub struct InlineFacts<'a> {
    /// Stable DOM prefix unique to the record on this page.
    pub prefix: &'a str,
    pub record_id: i64,
    pub version: i64,
    pub save_event: &'a str,
    pub values: &'a Map<String, Value>,
    pub display: &'a bilibi_datetime::DisplayContext,
    pub statuses: &'a CommitStates,
    pub editable: bool,
}

fn render(fragment: impl askama::Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}

impl CustomFields {
    /// Append the returned facts to the record's own group. Each editor
    /// commits one `cf_<key>`. The owner supplies its record picker (or
    /// read-only pill) for references, with its own search state and events.
    /// The callback receives the definition, field name, DOM id and held id.
    pub async fn inline_facts<'a>(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        definitions: &'a [Definition],
        record: InlineFacts<'_>,
        reference: impl Fn(&Definition, &str, &str, &str) -> Result<Html>,
    ) -> Result<Vec<Fact<'a>>> {
        let mut facts = Vec::with_capacity(definitions.len());
        for definition in definitions {
            let name = format!("cf_{}", definition.key);
            let id = format!("{}-{}", record.prefix, name.replace('_', "-"));
            let stored = record.values.get(&definition.key);
            let value = stored.and_then(Value::as_str).unwrap_or_default();
            let codes = match definition.kind {
                Kind::Choices => codes_of(stored),
                _ => vec![value],
            };
            let mut field = InlineField::new(
                &id,
                &name,
                format!("Edit {}", definition.label),
                codes.join(","),
            )
            .version(record.version)
            .allow_empty()
            .status(record.statuses.get(&name));
            field.save_event = record.save_event.into();
            field.id_value = record.record_id.to_string();
            field.editable = record.editable;
            field.hint = definition.help.clone().unwrap_or_default();
            let html = match definition.kind {
                Kind::Reference => reference(definition, &name, &id, value)?,
                Kind::Choice | Kind::Choices => {
                    let text = self.choice_text(client, scope, definition, stored).await?;
                    let display = Html::text(if text.is_empty() { "—" } else { &text });
                    let editor = if record.editable {
                        let parent = definition
                            .parent_field
                            .as_ref()
                            .and_then(|key| record.values.get(key))
                            .and_then(Value::as_str);
                        let options = self
                            .choice_options(client, scope, definition, &codes, parent)
                            .await?;
                        if definition.kind == Kind::Choices {
                            render(
                                MultiSelect::new(format!("{id}-input"), &name)
                                    .label(&definition.label)
                                    .in_fact()
                                    .options(options)
                                    .values(codes.into_iter().map(str::to_owned).collect())
                                    .wrapper_class("mb-0"),
                            )?
                        } else {
                            render(
                                Combobox::new(format!("{id}-input"), &name)
                                    .aria_label(&field.label)
                                    .value(value)
                                    .options(options)
                                    .wrapper_class("mb-0"),
                            )?
                        }
                    } else {
                        Html::EMPTY
                    };
                    render(InlineChoice {
                        field,
                        display,
                        editor,
                    })?
                }
                Kind::LongText => render(InlineLongText { field, rows: 5 })?,
                Kind::Boolean => {
                    let editor = Field::named(&name)
                        .id(format!("{id}-input"))
                        .label(&definition.label)
                        .value(value)
                        .kind(InputKind::Switch);
                    render(InlineChoice {
                        field,
                        display: Html::text(match value {
                            "true" => "Yes",
                            "false" => "No",
                            _ => "—",
                        }),
                        editor: render(editor)?,
                    })?
                }
                Kind::Date => {
                    field = field.input_type("date");
                    if let Ok(date) = value.parse::<jiff::civil::Date>() {
                        field = field.display_value(record.display.render_date(date));
                    }
                    render(InlineEdit { field })?
                }
                Kind::Email => render(InlineEdit {
                    field: field.input_type("email"),
                })?,
                Kind::Phone => render(InlineEdit {
                    field: field.input_type("tel"),
                })?,
                Kind::Link => render(InlineEdit {
                    field: field.input_type("url"),
                })?,
                Kind::Text | Kind::Number => render(InlineEdit { field })?,
            };
            facts.push(Fact {
                title: &definition.label,
                id: "",
                value: html,
            });
        }
        Ok(facts)
    }
}
