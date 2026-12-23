//! The Create company page (`/companies/create`) and its form parsing.
use super::fields;
use super::views::{
    back, badge, card, custom_picker, options, page, parent_picker, parent_pill, render,
    CustomPickers, ParentPicker,
};
use crate::{FieldError, NewCompany};
use askama::Template;
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::*;
use serde_json::Value;
use std::{collections::HashMap, sync::Arc};
use tokio_postgres::GenericClient;

bilibi_table_columns::table_columns! { "core/company",
    pub(super) static DUPLICATES = bilibi_table_columns::TableColumns::new("companies")
        .viewed_by(&[crate::VIEW, crate::LIST]);
}

#[derive(Template)]
#[template(path = "create.html")]
struct CreateBody {
    header: Html,
    summary: Html,
    form: Html,
    candidates: Html,
    confirmation: Html,
}

#[derive(Template)]
#[template(path = "duplicate_confirm.html")]
struct DuplicateConfirm<'a> {
    confirm_key: &'a str,
    body: Html,
}

pub(super) struct CreateState<'a> {
    pub values: &'a HashMap<String, String>,
    pub errors: &'a [FieldError],
    pub candidates: &'a [crate::DuplicateCandidate],
    pub columns: &'a ListColumns,
    pub confirming: bool,
    pub confirm_key: &'a str,
    pub likely: bool,
    pub reason: &'a str,
    pub parent: ParentPicker<'a>,
    pub custom: &'a CustomPickers,
}

pub(super) fn duplicate_builtins() -> Vec<BuiltinColumn> {
    [
        ("name", "Company"),
        ("status", "Status"),
        ("score", "Score"),
        ("facts", "Matched facts"),
    ]
    .into_iter()
    .map(|(id, label)| {
        let column = BuiltinColumn::new(id, label);
        match id {
            "name" | "status" => column.grid_field(format!("companies.{id}")),
            _ => column,
        }
    })
    .collect()
}

pub(super) async fn create(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    picklists: &bilibi_picklists::PickLists,
    state: CreateState<'_>,
) -> Result<String> {
    let CreateState {
        values,
        errors,
        candidates,
        columns,
        confirming,
        confirm_key,
        likely,
        reason,
        parent,
        custom,
    } = state;
    bilibi_authz::authorize_key(client, scope, crate::CREATE).await?;
    let masked = crate::field_contributions::effective_restrictions(client, scope).await?;
    let words = bilibi_grid::RecordWords::load(client, scope, "companies").await?;
    let opts = options(client, true).await?;
    const PRIMARY_FIELDS: [(&str, InputKind, &str); 6] = [
        ("name", InputKind::Text, "Company display name"),
        (
            "legal_name",
            InputKind::Text,
            "Registered legal entity name",
        ),
        ("jurisdiction", InputKind::Select, ""),
        ("legal_entity_type_id", InputKind::Select, ""),
        ("registration_number", InputKind::Text, ""),
        ("tax_id", InputKind::Text, ""),
    ];
    const SECONDARY_FIELDS: [(&str, InputKind, &str); 6] = [
        ("email", InputKind::Email, ""),
        ("phone", InputKind::Tel, ""),
        ("website", InputKind::Text, "example.com"),
        ("parent_id", InputKind::Select, ""),
        ("code", InputKind::Text, ""),
        ("status", InputKind::Select, ""),
    ];
    let render_builtin = |spec: &[(&str, InputKind, &str)]| -> Result<Vec<Html>> {
        let mut rendered = Vec::with_capacity(spec.len());
        for &(name, kind, placeholder) in spec {
            let label = words.get(&fields::get(name));
            let id = format!("company-{}", name.replace('_', "-"));
            if masked.contains(name) {
                rendered.push(render(&RestrictedField::new(&id, label))?);
                continue;
            }
            let field_errors = told(errors, name, label);
            if name == "parent_id" {
                let selected = parent
                    .chosen
                    .map(|(id, label)| (id, parent_pill(id, label, false, false)));
                rendered.push(parent_picker(
                    &parent,
                    label,
                    selected,
                    ("pick_parent", "clear_parent"),
                    field_errors,
                )?);
                continue;
            }
            let current = values.get(name).cloned().unwrap_or_default();
            if name == "legal_entity_type_id" {
                rendered.push(render(
                    &Combobox::new(&id, name)
                        .label(label)
                        .value(&current)
                        .options(opts.types.clone())
                        .placeholder("Select legal entity type…")
                        .errors(field_errors),
                )?);
                continue;
            }
            if name == "jurisdiction" {
                rendered.push(render(
                    &Combobox::new(&id, name)
                        .label(label)
                        .value(&current)
                        .options(opts.countries.clone())
                        .placeholder("Select country…")
                        .errors(field_errors),
                )?);
                continue;
            }
            let mut field = Field::named(name)
                .id(id)
                .kind(kind)
                .label(label)
                .value(current)
                .placeholder(placeholder)
                .errors(field_errors);
            if ["name", "status"].contains(&name) {
                field = field.required();
            }
            field = match name {
                "status" => field.options(choices(&[("Active", "active"), ("Pending", "pending")])),
                "code" => field
                    .hint("Clear the code to generate one automatically.")
                    .attr("maxlength", "255")
                    .attr("data-edited-marker", "code_edited"),
                "phone" | "tax_id" => field.attr("maxlength", "64"),
                "email" => field.attr("maxlength", "254"),
                "name" => field.attr("maxlength", "160"),
                _ => field.attr("maxlength", "255"),
            };
            if name == "name" {
                field.attrs.autofocus = true;
            }
            rendered.push(render(&field)?);
        }
        Ok(rendered)
    };
    let primary_fields = render_builtin(&PRIMARY_FIELDS)?;
    let secondary_fields = render_builtin(&SECONDARY_FIELDS)?;
    let secondary_open = errors.iter().any(|error| {
        matches!(
            error.field.as_ref(),
            "email" | "phone" | "website" | "parent_id" | "code" | "status"
        )
    }) || parent.chosen.is_some()
        || !parent.query.is_empty()
        || ["email", "phone", "website"]
            .iter()
            .any(|name| values.get(*name).is_some_and(|v| !v.trim().is_empty()))
        || values
            .get("status")
            .is_some_and(|v| !v.is_empty() && v != "active");
    let mut secondary_body = Html::EMPTY;
    for field in secondary_fields {
        secondary_body.push(&field);
    }
    let secondary_fold = render(&Fold {
        id: "company-create-more",
        title: "Contact and organisation",
        summary: "Email, phone, website, parent company, code and status.",
        open: secondary_open,
        body: secondary_body,
    })?;
    let custom_definitions =
        crate::field_contributions::definitions().map_err(|_| Error::Internal)?;
    let mut extension_fields = Vec::new();
    for (_, definition) in &custom_definitions {
        if masked.contains(definition.id) {
            extension_fields.push(render(&RestrictedField::new(
                format!("company-{}", definition.id),
                words.field(definition.id, definition.label),
            ))?);
            continue;
        }
        let label = words.field(definition.id, definition.label);
        let field_errors = told(errors, definition.id, label);
        let mut field = Field::named(definition.id)
            .id(format!("company-{}", definition.id))
            .label(label)
            .value(values.get(definition.id).cloned().unwrap_or_default())
            .errors(field_errors.clone());
        match definition.kind {
            crate::CompanyFieldKind::Text { max_length } => {
                field = field.kind(InputKind::Text).attr(
                    "maxlength",
                    &max_length
                        .min(crate::field_contributions::MAX_TEXT_FIELD_LENGTH)
                        .to_string(),
                );
            }
            crate::CompanyFieldKind::Date => field = field.kind(InputKind::Date),
            crate::CompanyFieldKind::Choice { picklist } => {
                let choices = picklists.choices(client, scope, picklist, None).await?;
                let value = match values.get(definition.id) {
                    Some(value) => value.clone(),
                    None => picklists
                        .default(client, scope, picklist)
                        .await?
                        .unwrap_or_default(),
                };
                extension_fields.push(render(
                    &Combobox::new(format!("company-{}", definition.id), definition.id)
                        .label(label)
                        .value(value)
                        .options(choices)
                        .errors(field_errors),
                )?);
                continue;
            }
        }
        extension_fields.push(render(&field)?);
    }
    let mut additional_fields = Html::EMPTY;
    if !extension_fields.is_empty() {
        additional_fields.push(&render(&SectionHeading {
            title: "Additional fields",
            ..SectionHeading::default()
        })?);
        for field in &extension_fields {
            additional_fields.push(field);
        }
    }
    let custom_fields = crate::field_contributions::custom_fields().map_err(|_| Error::Internal)?;
    let custom_defs = custom_fields
        .active(
            client,
            scope,
            crate::field_contributions::CUSTOM_RECORD_TYPE,
        )
        .await?;
    if !custom_defs.is_empty() {
        additional_fields.push(&render(&SectionHeading {
            title: "Custom fields",
            ..SectionHeading::default()
        })?);
        for definition in &custom_defs {
            let name = crate::field_contributions::custom_name(&definition.key);
            let field_errors = told(errors, &name, &definition.label);
            let value = values.get(&name).cloned().unwrap_or_default();
            let parent = definition
                .parent_field
                .as_ref()
                .and_then(|key| values.get(&crate::field_contributions::custom_name(key)))
                .map(String::as_str)
                .filter(|code| !code.is_empty());
            match definition.kind {
                bilibi_custom_fields::Kind::Choices => {
                    let posted = values
                        .get(&format!("{name}[]"))
                        .cloned()
                        .unwrap_or_default();
                    let mut codes: Vec<String> =
                        bilibi_custom_fields::codes_of(Some(&bilibi_custom_fields::codes_value([
                            posted.as_str(),
                        ])))
                        .into_iter()
                        .map(str::to_owned)
                        .collect();
                    let options = custom_fields
                        .choice_options(client, scope, definition, &[], parent)
                        .await?;
                    codes.retain(|code| options.iter().any(|option| &option.value == code));
                    let mut select =
                        MultiSelect::new(format!("company-{}", name.replace('_', "-")), &name)
                            .label(&definition.label)
                            .options(options)
                            .values(codes)
                            .errors(field_errors);
                    if let Some(help) = &definition.help {
                        select = select.hint(help);
                    }
                    additional_fields.push(&render(&select)?);
                    continue;
                }
                bilibi_custom_fields::Kind::Reference => {
                    let selected = custom.chosen.get(&name).map(|chosen| {
                        (
                            format!("{}:{}", chosen.reference.kind, chosen.id),
                            chosen.pill(format!("company-{}-pill", name.replace('_', "-")), false),
                        )
                    });
                    additional_fields.push(&custom_picker(
                        custom,
                        definition,
                        &name,
                        selected,
                        field_errors,
                        false,
                    )?);
                    continue;
                }
                _ => {}
            }
            if let (bilibi_custom_fields::Kind::Choice, Some(list)) =
                (definition.kind, definition.picklist.as_deref())
            {
                let value = if values.contains_key(&name) || definition.parent_field.is_some() {
                    value
                } else {
                    picklists
                        .default(client, scope, list)
                        .await?
                        .unwrap_or_default()
                };
                let options = custom_fields
                    .choice_options(client, scope, definition, &[], parent)
                    .await?;
                let value = if options.iter().any(|choice| choice.value == value) {
                    value
                } else {
                    String::new()
                };
                additional_fields.push(&render(
                    &Combobox::new(format!("company-{}", name.replace('_', "-")), &name)
                        .label(&definition.label)
                        .value(value)
                        .options(options)
                        .errors(field_errors),
                )?);
                continue;
            }
            let mut field = Field::named(&name)
                .id(format!("company-{}", name.replace('_', "-")))
                .label(&definition.label)
                .value(value)
                .errors(field_errors);
            if let Some(help) = &definition.help {
                field = field.hint(help);
            }
            field = match definition.kind {
                bilibi_custom_fields::Kind::Date => field.kind(InputKind::Date),
                bilibi_custom_fields::Kind::Number => {
                    field.kind(InputKind::Text).attr("inputmode", "decimal")
                }
                bilibi_custom_fields::Kind::LongText => {
                    field.kind(InputKind::Textarea).attr("rows", "5")
                }
                bilibi_custom_fields::Kind::Boolean => field.kind(InputKind::Switch),
                bilibi_custom_fields::Kind::Email => field.kind(InputKind::Email),
                bilibi_custom_fields::Kind::Phone => field.kind(InputKind::Tel),
                bilibi_custom_fields::Kind::Link => field.kind(InputKind::Url),
                bilibi_custom_fields::Kind::Text
                | bilibi_custom_fields::Kind::Choice
                | bilibi_custom_fields::Kind::Choices
                | bilibi_custom_fields::Kind::Reference => field.kind(InputKind::Text),
            };
            additional_fields.push(&render(&field)?);
        }
    }
    let mut data_body = Html::EMPTY;
    for name in ["scope_activities", "metadata"] {
        let label = words.get(&fields::get(name));
        data_body.push(&render(
            &Field::named(name)
                .id(format!("company-{}", name.replace('_', "-")))
                .label(label)
                .kind(InputKind::Textarea)
                .placeholder(if name == "metadata" {
                    r#"{"employee_count":120}"#
                } else {
                    r#"{"industry":"Manufacturing"}"#
                })
                .value(values.get(name).cloned().unwrap_or_default())
                .errors(told(errors, name, label)),
        )?);
    }
    let data_open = errors
        .iter()
        .any(|error| matches!(error.field.as_ref(), "scope_activities" | "metadata"))
        || ["scope_activities", "metadata"]
            .iter()
            .any(|name| values.get(*name).is_some_and(|v| !v.trim().is_empty()));
    let data_fold = render(&Fold {
        id: "company-create-data",
        title: "Additional data",
        summary: "Business activities and extra attributes.",
        open: data_open,
        body: data_body,
    })?;
    let header = render(&Header {
        title: Html::text("Create company"),
        subtitle: "",
        actions: back("company-create-back")?,
        ..Header::default()
    })?;
    let mut body = Html::EMPTY;
    for field in primary_fields {
        body.push(&field);
    }
    body.push(&secondary_fold);
    body.push(&additional_fields);
    body.push(&data_fold);
    let mut actions = render(&Button {
        id: "company-cancel",
        href: "/companies",
        body: Html::text("Cancel"),
        ..Button::default()
    })?;
    if likely {
        actions.push(&render(&Button {
            id: "company-create-anyway",
            button_type: "submit",
            name: "intent",
            value: "anyway",
            body: Html::text("Create anyway"),
            ..Button::default()
        })?);
    }
    actions.push(&render(&Button {
        id: "company-save",
        button_type: "submit",
        variant: ButtonVariant::Primary,
        working: "Creating…",
        body: Html::text("Create company"),
        ..Button::default()
    })?);
    let form = Form {
        id: "company-form",
        event: "validate_company",
        change: true,
        class: "",
        body,
        actions,
    };
    let form = card(
        "company-create-fields",
        form.submit_event_unvalidated("create_company")
            .map_err(|_| Error::Internal)?,
        false,
    )?;
    let mut summary = ErrorSummary::new("company-create-errors");
    for error in errors {
        let label = if error.field == "create_anyway" {
            "Reason for creating another company".into()
        } else if let Some(item) = fields::ALL.iter().find(|item| item.id == error.field) {
            words.get(item).to_owned()
        } else if let Some(def) = custom_defs
            .iter()
            .find(|def| crate::field_contributions::custom_name(&def.key) == error.field)
        {
            def.label.clone()
        } else if let Some((_, def)) = custom_definitions
            .iter()
            .find(|(_, def)| def.id == error.field)
        {
            words.field(def.id, def.label).to_owned()
        } else {
            String::new()
        };
        summary.push(
            if error.field == "create_anyway" {
                "company-create-anyway".into()
            } else {
                format!("company-{}", error.field.replace('_', "-"))
            },
            summary_sentence(&label, &error.message),
        );
    }
    let mut candidate_body = Html::EMPTY;
    if likely {
        candidate_body.push(&render(&SectionHeading {
            title: "Possible duplicates",
            id: "company-duplicates",
            description: if candidates.is_empty() {
                "Likely duplicate companies exist that you cannot see. Give a reason to create another one."
            } else {
                "Use an existing company, or give a reason to create another one."
            },
            ..SectionHeading::default()
        })?);
    }
    if !candidates.is_empty() {
        let state = ListState::parse(
            &HashMap::new(),
            Arc::new(ListSpec {
                page_sizes: vec![100],
                default_page_size: 100,
                ..ListSpec::default()
            }),
        )
        .map_err(|_| Error::Internal)?;
        let rows = candidates
            .iter()
            .take(state.page_size as usize)
            .map(|c| {
                let mut row = FlexRow::new(c.id.to_string())
                    .slot("name", Html::text(&c.name))
                    .slot("status", badge(&c.status)?)
                    // money-rounding: a match score, not an amount.
                    .slot("score", Html::text(&format!("{:.2}", c.score)))
                    .slot(
                        "facts",
                        Html::text(
                            &c.matched_facts
                                .iter()
                                .map(|s| match s.as_str() {
                                    "registration_number" => "Registration number",
                                    "website" => "Website host",
                                    "email" => "Email domain",
                                    "phone" => "Phone",
                                    _ => "Name",
                                })
                                .collect::<Vec<_>>()
                                .join(", "),
                        ),
                    );
                row.actions = render(&ActionLink {
                    id: &format!("company-use-{}", c.id),
                    href: &format!("/companies/{}", c.id),
                    title: "Use existing",
                    body: Html::text("Use existing"),
                    ..ActionLink::default()
                })?;
                Ok(row)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut table = FlexTable::new(&columns.id, columns.flex_columns(), rows);
        table.event = "duplicate_grid";
        columns.apply_to(&mut table);
        table.actions = true;
        table.caption = "Possible duplicate companies";
        candidate_body.push(&render(&table)?);
    }
    let confirmation = if confirming {
        let field = render(
            &Field::named("reason")
                .id("company-duplicate-reason")
                .label("Reason for creating another company")
                .kind(InputKind::Textarea)
                .value(reason)
                .required()
                .attr("maxlength", "500")
                .errors(told(
                    errors,
                    "create_anyway",
                    "Reason for creating another company",
                )),
        )?;
        let body = render(&Form {
            id: "company-duplicate-reason-form",
            event: "duplicate_reason",
            change: true,
            class: "",
            body: field,
            actions: Html::EMPTY,
        })?;
        candidate_body.push(&body);
        render(&DuplicateConfirm {
            confirm_key,
            body: std::mem::replace(&mut candidate_body, Html::EMPTY),
        })?
    } else {
        Html::EMPTY
    };
    page(
        "company-create-page",
        PageVariant::Form,
        render(&CreateBody {
            header,
            summary: render(&summary)?,
            form,
            candidates: candidate_body,
            confirmation,
        })?,
    )
}

pub(super) fn new_company(
    values: &HashMap<String, String>,
) -> (
    NewCompany,
    crate::CompanyFieldValues,
    Option<Value>,
    Option<Value>,
    Vec<FieldError>,
) {
    let text = |name| values.get(name).filter(|s| !s.trim().is_empty()).cloned();
    let mut errors = Vec::new();
    let mut id = |name: &'static str| match text(name) {
        None => None,
        Some(v) => match v.parse::<i64>() {
            Ok(v) if v > 0 => Some(v),
            _ => {
                errors.push(FieldError::new(name, "is invalid"));
                None
            }
        },
    };
    let new = NewCompany {
        name: text("name").unwrap_or_default(),
        code: text("code"),
        status: text("status"),
        parent_id: id("parent_id"),
        legal_name: text("legal_name"),
        registration_number: text("registration_number"),
        tax_id: text("tax_id"),
        legal_entity_type_id: id("legal_entity_type_id"),
        jurisdiction: text("jurisdiction"),
        email: text("email"),
        phone: text("phone"),
        website: text("website"),
        ..NewCompany::default()
    };
    let mut company_fields = crate::CompanyFieldValues::new();
    if let Ok(definitions) = crate::field_contributions::definitions() {
        for (_, definition) in definitions {
            if let Some(value) = text(definition.id) {
                company_fields.insert(definition.id.into(), Value::String(value));
            }
        }
    }
    let custom: serde_json::Map<String, Value> = values
        .iter()
        .filter_map(|(name, value)| {
            let key = name.strip_prefix("cf_")?;
            match key.strip_suffix("[]") {
                Some(key) => Some((key, bilibi_custom_fields::codes_value([value.as_str()]))),
                None => Some((key, Value::String(value.trim().to_owned())))
                    .filter(|(_, value)| value.as_str() != Some("")),
            }
        })
        .filter(|(_, value)| !value.is_null())
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    if !custom.is_empty() {
        company_fields.insert(
            crate::field_contributions::CUSTOM.into(),
            Value::Object(custom),
        );
    }
    let mut object = |name: &'static str| {
        text(name).and_then(|value| match serde_json::from_str::<Value>(&value) {
            Ok(v) if v.is_object() => Some(v),
            _ => {
                errors.push(FieldError::new(name, "must be a valid JSON object"));
                None
            }
        })
    };
    let activities = object("scope_activities");
    let metadata = object("metadata");
    for (name, value) in values {
        if let Some(field) = name
            .strip_suffix("[]")
            .filter(|field| field.starts_with("cf_"))
        {
            if value
                .split(',')
                .filter(|code| !code.trim().is_empty())
                .count()
                > bilibi_picklists::VALUES_MAX
            {
                errors.push(FieldError::new_owned(
                    field.to_owned(),
                    format!("must have at most {} choices", bilibi_picklists::VALUES_MAX),
                ));
            }
        }
    }
    (new, company_fields, activities, metadata, errors)
}

/// Turns the browser form's parsed values into `core.company.create` input.
/// Custom fields use the operation's typed pair dialect rather than exposing
/// the module's stored object shape to the page caller.
pub(super) fn operation_input(
    new: &NewCompany,
    fields: &crate::CompanyFieldValues,
    activities: Option<Value>,
    metadata: Option<Value>,
) -> Result<Value> {
    let mut input = serde_json::to_value(new).map_err(|_| Error::Internal)?;
    let object = input.as_object_mut().ok_or(Error::Internal)?;
    object.retain(|_, value| !value.is_null());
    for (field, value) in fields {
        if field != crate::field_contributions::CUSTOM {
            object.insert(field.clone(), value.clone());
            continue;
        }
        let custom = value.as_object().ok_or(Error::Internal)?;
        let pairs = custom
            .iter()
            .map(|(key, value)| {
                if value.is_array() {
                    serde_json::json!({"key":key,"values":value})
                } else {
                    serde_json::json!({"key":key,"value":value})
                }
            })
            .collect();
        object.insert(field.clone(), Value::Array(pairs));
    }
    for (field, value) in [("scope_activities", activities), ("metadata", metadata)] {
        if let Some(value) = value {
            object.insert(field.into(), value);
        }
    }
    Ok(input)
}

fn told(errors: &[FieldError], field: &str, label: &str) -> Vec<String> {
    errors
        .iter()
        .filter(|error| error.field == field)
        .map(|error| error_sentence(label, &error.message))
        .collect()
}
