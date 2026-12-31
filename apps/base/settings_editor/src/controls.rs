//! Askama fragments and value controls for `/system/settings`.
use crate::{
    access,
    choices::{ChoiceOption, FieldChoices},
    form::{self, Field, Plan},
    web::{Core, Picked, GLOBAL, GLOBAL_LABEL, IMAGE_UPLOAD, TENANT, TENANT_LABEL},
    ImageSetting, COMPANY_MANAGE,
};
use askama::Template;
use bilibi_database::{Error, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_settings::ValueType;
use bilibi_step_up::{InlinePrompt, StepUp};
use bilibi_tenancy::{OrganisationSearch, Scope};
use bilibi_ui::{
    choices,
    forms::{Field as Control, InputKind},
    Button, ButtonVariant, Choice, CommitStatus, ConfirmDialog, EmptyState, FilterToolbar,
    FlashMap, FlexRow, Form, Html, IdentityImage, InlineForm, ListState, Modal, ModalWidth,
    MultiSelect, ProofMethod, SecretInput, StepUpSlot, ToolbarControl, Uploads, SECRET_MASK,
};
use serde_json::Value;
use std::collections::BTreeSet;
use tokio_postgres::GenericClient;

pub(super) fn displayed(field: &Field, image: bool) -> String {
    let text = if image {
        field
            .value
            .as_i64()
            .map_or_else(String::new, |_| "Image uploaded".into())
    } else if field.encrypted() {
        if field.stored_secret {
            SECRET_MASK.into()
        } else {
            String::new()
        }
    } else if let Some(resolved) = &field.resolved {
        match resolved {
            FieldChoices::Select(options) => {
                label_of(options, field.value.as_str().unwrap_or_default())
            }
            FieldChoices::MultiSelect { options, selected }
            | FieldChoices::TextList {
                options, selected, ..
            } => selected
                .iter()
                .map(|value| label_of(options, value))
                .collect::<Vec<_>>()
                .join(", "),
            FieldChoices::Keyed(rows) => rows
                .iter()
                .filter(|row| !row.value.is_empty())
                .map(|row| format!("{}: {}", row.key.label, label_of(&row.choices, &row.value)))
                .collect::<Vec<_>>()
                .join(", "),
        }
    } else {
        match field.value {
            Value::Bool(true) => "Yes".into(),
            Value::Bool(false) => "No".into(),
            _ => form::input_value(field),
        }
    };
    if text.is_empty() {
        "Not set".into()
    } else {
        text
    }
}

fn current_value(field: &Field, draft: Option<&str>) -> String {
    draft.map_or_else(|| form::input_value(field), str::to_owned)
}

/// The action `EmptyState::forbidden` completes into "You do not have
/// permission to ...", naming each capability the actor lacks.
pub(super) fn withheld_wording(capabilities: &BTreeSet<&str>) -> String {
    let names: Vec<&str> = capabilities.iter().copied().collect();
    match names.as_slice() {
        [one] => format!("see the settings in this group, each of which needs {one}"),
        [rest @ .., last] => format!(
            "see the settings in this group; each setting needs its own permission, and this group uses {} and {last}",
            rest.join(", ")
        ),
        [] => String::new(),
    }
}

pub(super) fn control(
    field: &Field,
    can_reveal: bool,
    keyed: bool,
    draft: Option<&str>,
    inline_reveal: bool,
    install_seeded_global: bool,
) -> Result<Html> {
    let id = format!("input-{}", field.dom());
    let name = format!("settings[{}]", field.key);
    if field.definition.value_type == ValueType::Boolean {
        render(
            Control::named(name)
                .id(id)
                .kind(InputKind::Select)
                .label(field.editor.label)
                .options(choices(&[("Yes", "true"), ("No", "false")]))
                .value(current_value(field, draft))
                .wrapper_class("mb-0"),
        )
    } else if field.encrypted() {
        let mut secret = SecretInput::new(id, name, field.editor.label)
            .autocomplete("off")
            .wrapper_class("mb-0");
        if field.stored_secret {
            secret = secret.stored();
            if can_reveal && field.revealable() && !inline_reveal {
                secret = secret.stored_reveal("request_secret_reveal", field.key);
            }
        }
        if !keyed {
            secret = secret.readonly();
        }
        render(secret)
    } else if let Some(resolved) = &field.resolved {
        choice_control(field, &id, &name, resolved, draft, install_seeded_global)
    } else {
        render(
            Control::named(name)
                .id(id)
                .label(field.editor.label)
                .value(current_value(field, draft))
                .hint(if install_seeded_global {
                    "Edit to replace this installation value, which Restore defaults keeps."
                } else {
                    "Clear this field to use the inherited value."
                })
                .autocomplete("off")
                .wrapper_class("mb-0"),
        )
    }
}

fn choice_control(
    field: &Field,
    id: &str,
    name: &str,
    resolved: &FieldChoices,
    draft: Option<&str>,
    install_seeded_global: bool,
) -> Result<Html> {
    match resolved {
        FieldChoices::Select(options) => {
            let current = current_value(field, draft);
            render(
                Control::named(name)
                    .id(id)
                    .kind(InputKind::Select)
                    .label(field.editor.label)
                    .options(select_options(
                        (!install_seeded_global).then_some("Use inherited value"),
                        options,
                        &current,
                    ))
                    .value(current)
                    .hint(if install_seeded_global {
                        "Choose a value. Restore defaults keeps installation settings."
                    } else {
                        "Choose a value, or the inherited one."
                    })
                    .wrapper_class("mb-0"),
            )
        }
        FieldChoices::MultiSelect { options, selected } => {
            let values = draft.map(listed).unwrap_or_else(|| selected.clone());
            multi_select(field, id, name, options, values)
        }
        FieldChoices::TextList {
            options,
            selected,
            separators,
        } => {
            let values = draft
                .map(|text| crate::choices::text_entries(text, separators))
                .unwrap_or_else(|| selected.clone());
            multi_select(field, id, name, options, values)
        }
        FieldChoices::Keyed(rows) => {
            let drafted = draft.map(|text| {
                serde_json::from_str::<serde_json::Map<String, Value>>(text).unwrap_or_default()
            });
            let mut body = Html::EMPTY;
            for (index, row) in rows.iter().enumerate() {
                let value = match &drafted {
                    Some(map) => map
                        .get(&row.key.value)
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                    None => &row.value,
                };
                let hint = if index + 1 == rows.len() {
                    "Set every row to None to use the inherited value."
                } else {
                    ""
                };
                body.push(&render(
                    Control::named(format!("settings[{}][k{index}]", field.key))
                        .kind(InputKind::Hidden)
                        .value(&row.key.value),
                )?);
                body.push(&render(
                    Control::named(format!("settings[{}][v{index}]", field.key))
                        .id(format!("{id}-{index}"))
                        .kind(InputKind::Select)
                        .label(&row.key.label)
                        .options(select_options(Some("None"), &row.choices, value))
                        .value(value)
                        .hint(hint)
                        .wrapper_class("mb-0"),
                )?);
            }
            if rows.is_empty() {
                body.push(&render(
                    Control::named(name)
                        .kind(InputKind::Hidden)
                        .value(form::input_value(field)),
                )?);
            }
            render(KeyedRows { rows: body })
        }
    }
}

fn multi_select(
    field: &Field,
    id: &str,
    name: &str,
    options: &[ChoiceOption],
    values: Vec<String>,
) -> Result<Html> {
    render(
        MultiSelect::new(id, name)
            .label(field.editor.label)
            .options(ui_options(options))
            .values(values)
            .placeholder("None selected")
            .hint("Tick values to keep, or untick all to inherit.")
            .wrapper_class("mb-0")
            // What will be saved is read in full before Save.
            .wrap_chips(),
    )
}

fn label_of(options: &[ChoiceOption], value: &str) -> String {
    options
        .iter()
        .find(|option| option.value == value)
        .map(|option| option.label.clone())
        .unwrap_or_else(|| value.to_owned())
}

fn ui_options(options: &[ChoiceOption]) -> Vec<Choice> {
    options
        .iter()
        .map(|option| Choice::new(&option.label, &option.value))
        .collect()
}

/// A select offers its optional blank choice first. The current value is always
/// an option, even when the owner stopped offering it.
fn select_options(blank: Option<&str>, options: &[ChoiceOption], current: &str) -> Vec<Choice> {
    let mut choices = blank.map_or_else(Vec::new, |label| vec![Choice::new(label, "")]);
    choices.extend(ui_options(options));
    if !current.is_empty() && !options.iter().any(|option| option.value == current) {
        choices.push(Choice::new(current, current));
    }
    choices
}

/// The list a multi-select draft holds, or nothing when it is not JSON.
fn listed(text: &str) -> Vec<String> {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|value| value.as_array().cloned())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Template)]
#[template(source = r#"<div class="space-y-2">{{ rows }}</div>"#, ext = "html")]
struct KeyedRows {
    rows: Html,
}

/// The six-box field for `keys`, or empty while every key's window holds.
pub(super) async fn inline_block(
    step_up: &StepUp,
    scope: &Scope,
    id: &str,
    keys: &[&str],
    back: &str,
    error: &str,
) -> Result<Html> {
    let prompt = step_up.inline_prompt(scope, keys, back).await?;
    let slot = match prompt {
        InlinePrompt::Hidden => StepUpSlot::Hidden,
        InlinePrompt::Unavailable => StepUpSlot::Unavailable,
        InlinePrompt::Setup { href } => StepUpSlot::Setup { href },
        InlinePrompt::Code { methods } => StepUpSlot::Code {
            methods: methods
                .iter()
                .map(|method| {
                    ProofMethod::new(method.id, method.label, method.code_length, method.numeric)
                })
                .collect(),
        },
    };
    slot.render(id, error).map_err(|_| Error::Internal)
}

#[derive(Template)]
#[template(path = "settings.html")]
pub(super) struct SettingsView<'a> {
    pub flash: FlashMap<'a>,
    pub header: Html,
    pub scopes: Html,
    pub table: Html,
    pub toolbar: Html,
    pub restore: Html,
    pub dialog: Html,
}

#[derive(Template)]
#[template(
    source = r#"{% import "lists.html" as lists %}{% call lists::empty_state(e=state) %}{% endcall %}"#,
    ext = "html"
)]
pub(super) struct Withheld {
    pub state: EmptyState,
}

#[derive(Template)]
#[template(
    source = r#"<div class="flex items-center gap-3"><span class="shrink-0">{{ preview }}</span><span class="text-xs text-ink-muted">{% if has_image %}Current {{ label }}{% else %}No {{ label }} set{% endif %}</span></div><div class="mt-2">{{ input }}</div>"#,
    ext = "html"
)]
pub(super) struct ImageControl {
    pub preview: Html,
    pub input: Html,
    pub has_image: bool,
    pub label: String,
}

/// A value cell with its image on the value's own line: the image keeps the
/// trigger's block padding, so both start at the same height.
#[derive(Template)]
#[template(
    source = r#"<div id="{{ id }}" class="flex min-w-0 items-start gap-2"><span class="shrink-0 py-0.5">{{ thumbnail }}</span>{{ cell }}</div>"#,
    ext = "html"
)]
pub(super) struct Thumbnailed {
    pub id: String,
    pub thumbnail: Html,
    pub cell: Html,
}

pub(super) struct RowArgs<'a> {
    pub field: &'a Field,
    pub is_global: bool,
    pub editing: bool,
    pub compact: bool,
    pub image: Option<&'static ImageSetting>,
    pub can_reveal: bool,
    pub keyed: bool,
    pub draft: Option<&'a str>,
    pub row_status: &'a CommitStatus,
    pub applies_to: String,
    /// Six boxes for the save, empty while that action's window holds.
    pub step_up: Html,
    /// Six boxes for showing a stored secret, empty while that window holds.
    pub reveal_step_up: Html,
}

pub(super) async fn build_row(
    client: &(impl GenericClient + Sync),
    core: &Core,
    scope: &Scope,
    uploads: &Uploads,
    args: RowArgs<'_>,
) -> Result<FlexRow> {
    let field = args.field;
    let install_seeded_global = args.is_global && field.install_seeded;
    let mut thumbnail = Html::EMPTY;
    let control = if args.image.is_some() {
        let url = match field.value.as_i64() {
            Some(asset) => core.media.stream_url(client, scope, asset).await.ok(),
            None => None,
        };
        let preview = match url.as_deref() {
            Some(url) => render(IdentityImage::company(Some(url)).preview())?,
            None => Html::EMPTY,
        };
        if let (false, Some(url)) = (args.editing, url.as_deref()) {
            thumbnail = render(IdentityImage::company(Some(url)))?;
        }
        let input = render(
            uploads
                .input(IMAGE_UPLOAD, format!("input-{}", field.dom()))
                .label(format!("New {}", field.editor.label.to_lowercase()))
                .hint("PNG, JPEG or WebP, up to 1 MiB."),
        )?;
        render(ImageControl {
            preview,
            input,
            has_image: field.value.as_i64().is_some(),
            label: field.editor.label.to_lowercase(),
        })?
    } else {
        control(
            field,
            args.can_reveal,
            args.keyed,
            args.draft,
            args.reveal_step_up
                .as_str()
                .contains("name=\"step_up_code\""),
            install_seeded_global,
        )?
    };
    let save = render(Button {
        variant: ButtonVariant::Primary,
        button_type: "submit",
        body: Html::text(if args.image.is_some() {
            "Upload"
        } else {
            "Save"
        }),
        ..Button::default()
    })?;
    let cancel = render(Button {
        button_type: "button",
        event: "cancel_setting",
        body: Html::text("Cancel"),
        ..Button::default()
    })?;
    let remove = args
        .image
        .is_some_and(|_| field.value.as_i64().is_some())
        .then(|| {
            render(Button {
                button_type: "button",
                event: "remove_image_setting",
                working: "Removing…",
                name: "key",
                value: field.key,
                body: Html::text("Remove"),
                ..Button::default()
            })
        })
        .transpose()?;
    let mut actions = vec![save];
    if let Some(remove) = remove {
        actions.push(remove);
    }
    actions.push(cancel);
    let form_id = format!("form-{}", field.dom());
    let mut body = control;
    if !args.step_up.is_empty() {
        body.push(&args.step_up);
    }
    body.push(&render(
        Control::named("key")
            .kind(InputKind::Hidden)
            .value(field.key),
    )?);
    let mut editor = Form {
        id: &form_id,
        event: if args.image.is_some() {
            "save_image_setting"
        } else if field.encrypted() {
            "save_secret_setting"
        } else {
            "save_settings"
        },
        class: "ui-compact-controls",
        body,
        actions: actions.into_iter().collect(),
        ..Form::default()
    }
    .posting(scope.csrf.as_str())
    .map_err(|_| Error::Internal)?;
    if !args.reveal_step_up.is_empty() {
        let mut reveal_body = args.reveal_step_up;
        reveal_body.push(&render(
            Control::named("key")
                .kind(InputKind::Hidden)
                .value(field.key),
        )?);
        let show = render(Button {
            variant: ButtonVariant::Primary,
            button_type: "submit",
            body: Html::text("Show stored value"),
            ..Button::default()
        })?;
        editor.push(
            &Form {
                id: &format!("reveal-{}", field.dom()),
                event: "request_secret_reveal",
                class: "ui-compact-controls mt-2",
                body: reveal_body,
                actions: show,
                ..Form::default()
            }
            .posting(scope.csrf.as_str())
            .map_err(|_| Error::Internal)?,
        );
    }
    let cell = render(InlineForm {
        compact: args.compact,
        id: format!("value-{}", field.dom()),
        key: field.key.into(),
        label: field.editor.label.into(),
        value: displayed(field, args.image.is_some()),
        hint: if field.overridden && install_seeded_global {
            "Set by installation".into()
        } else if field.overridden {
            "Set here".into()
        } else if let Some(source) = field.source {
            format!("Inherited from {}", source.as_str())
        } else {
            "Inherited from the default".into()
        },
        editing: args.editing,
        open_event: "edit_setting".into(),
        cancel_event: "cancel_setting".into(),
        form: editor,
        status: if args.editing {
            args.row_status.clone()
        } else {
            CommitStatus::None
        },
    })?;
    let mut row = FlexRow::new(field.key)
        .slot(
            "setting",
            render(bilibi_ui::InlineEdit {
                field: bilibi_ui::InlineField::new(
                    format!("name-{}", field.dom()),
                    field.key,
                    field.editor.label,
                    field.editor.label,
                )
                .readonly()
                .hint(if args.compact { "" } else { field.editor.help }),
            })?,
        )
        .slot(
            "value",
            if thumbnail.is_empty() {
                cell
            } else {
                render(Thumbnailed {
                    id: format!("thumbnail-{}", field.dom()),
                    thumbnail,
                    cell,
                })?
            },
        )
        .slot("scope", Html::text(&args.applies_to))
        .slot("area", Html::text(field.editor.group));
    row.dom_id = Some(format!("setting-{}", field.dom()));
    Ok(row)
}

pub(super) async fn scope_options(
    client: &(impl GenericClient + Sync),
    core: &Core,
    scope: &Scope,
    plan: &Plan,
    operator: bool,
    picked: &Picked,
    company_query: &str,
) -> Result<(Vec<(String, String)>, Html)> {
    let needle = company_query.trim().to_lowercase();
    if operator {
        let mut options: Vec<(String, String)> = [(GLOBAL_LABEL, GLOBAL), (TENANT_LABEL, TENANT)]
            .into_iter()
            .filter(|(label, _)| label.to_lowercase().contains(&needle))
            .map(|(label, value)| (label.to_owned(), value.to_owned()))
            .collect();
        let companies = if plan.capabilities.contains(COMPANY_MANAGE) {
            Some(
                core.parties
                    .selectable_organisations(
                        client,
                        scope,
                        COMPANY_MANAGE,
                        OrganisationSearch::text(company_query),
                    )
                    .await?,
            )
        } else {
            None
        };
        if let Some(company) = picked.company() {
            if needle.is_empty()
                && !companies
                    .iter()
                    .flatten()
                    .any(|found| found.id == company.id)
            {
                options.push((company.name.clone(), company.id.get().to_string()));
            }
        }
        options.extend(
            companies
                .iter()
                .flatten()
                .map(|company| (company.name.clone(), company.id.get().to_string())),
        );
        let scopes = if let Some(companies) = companies {
            if companies.is_empty() && needle.is_empty() {
                render(Withheld {
                    state: EmptyState::missing(
                        "No companies are available to manage.",
                        "Ask your administrator for access to a company.",
                    )
                    .id("company-settings-no-targets"),
                })?
            } else {
                Html::default()
            }
        } else {
            render(Withheld {
                state: EmptyState::forbidden("manage company settings")
                    .id("company-settings-withheld"),
            })?
        };
        return Ok((options, scopes));
    }
    let delegated_ids: Vec<OrganisationId> =
        access::delegated_companies(client, &core.settings, &core.parties, scope)
            .await?
            .into_iter()
            .filter(|company| !company.archived)
            .map(|company| company.id)
            .collect();
    let companies = if delegated_ids.is_empty() {
        Vec::new()
    } else {
        core.parties
            .find_organisations(
                client,
                scope,
                OrganisationSearch {
                    text: company_query,
                    among: Some(&delegated_ids),
                    limit: OrganisationSearch::HITS,
                },
            )
            .await?
    };
    let mut options = Vec::new();
    if let Some(company) = picked.company() {
        if needle.is_empty() && !companies.iter().any(|found| found.id == company.id) {
            options.push((company.name.clone(), company.id.get().to_string()));
        }
    }
    options.extend(
        companies
            .iter()
            .map(|company| (company.name.clone(), company.id.get().to_string())),
    );
    Ok((options, Html::default()))
}

pub(super) fn render_toolbar(
    list: &ListState,
    plan: &Plan,
    picked: &Picked,
    unset_scope: &str,
    company_query: &str,
    options: &[(String, String)],
) -> Result<Html> {
    let mut controls = vec![ToolbarControl::search(
        "settings-search",
        "search",
        "Search settings",
        &list.search,
        "Search settings",
    )];
    // Options come from the current authorized scope, before search or filtering.
    for (key, label, all, values) in [
        (
            "area",
            "Area",
            "All areas",
            plan.fields
                .iter()
                .map(|field| field.editor.group)
                .collect::<BTreeSet<_>>(),
        ),
        (
            "module",
            "Module",
            "All modules",
            plan.fields
                .iter()
                .map(|field| field.module)
                .collect::<BTreeSet<_>>(),
        ),
    ] {
        let mut choices_list = vec![(all, "")];
        choices_list.extend(values.into_iter().map(|value| (value, value)));
        controls.push(ToolbarControl::select(
            &format!("settings-{key}"),
            key,
            label,
            &list.filters[key],
            choices(&choices_list),
        ));
    }
    controls.push(ToolbarControl::combobox(
        "settings-company",
        "company",
        "Settings for",
        &Choice::new(picked.label(), picked.value()),
        unset_scope,
        company_query,
        choices(options),
    ));
    render(FilterToolbar::new("settings-search-form", controls))
}

pub(super) fn restore_dialog(
    picked: &Picked,
    pending_restore: Option<&[String]>,
    kept: usize,
    step_up: Html,
    csrf: &str,
) -> Result<Html> {
    let Some(held) = pending_restore else {
        return Ok(Html::EMPTY);
    };
    let scope_name = match picked {
        Picked::Global => "Server settings".to_owned(),
        Picked::Tenant => "this tenant's settings".to_owned(),
        Picked::Company(company) => format!("{} settings", company.name),
    };
    let consequence = format!(
        "This clears {} in {scope_name}, including any hidden by your search or filters.",
        form::count(held.len(), "changed setting").unwrap_or_default()
    );
    let detail = if kept > 0 {
        "Changed settings return to defaults while installation settings are kept."
    } else {
        "Each setting returns to its inherited value or default. This cannot be undone."
    };
    if step_up.is_empty() {
        return render(
            ConfirmDialog {
                id: "restore-defaults-confirm",
                consequence: &consequence,
                detail,
                confirm: "Restore",
                working: "Restoring…",
                confirm_event: "restore_defaults",
                cancel_event: "cancel_restore",
            }
            .destructive(),
        );
    }
    let cancel = render(Button {
        id: "restore-defaults-confirm-cancel",
        button_type: "button",
        event: "cancel_restore",
        body: Html::text("Cancel"),
        ..Button::default()
    })?;
    let confirm = render(Button {
        id: "restore-defaults-confirm-confirm",
        button_type: "submit",
        variant: ButtonVariant::Danger,
        working: "Restoring…",
        body: Html::text("Restore"),
        ..Button::default()
    })?;
    let mut actions = cancel;
    actions.push(&confirm);
    let form = Form {
        id: "restore-defaults-form",
        event: "restore_defaults",
        body: step_up,
        actions,
        ..Form::default()
    }
    .posting(csrf)
    .map_err(|_| Error::Internal)?;
    render(Modal {
        id: "restore-defaults-confirm",
        title: &consequence,
        cancel_event: "cancel_restore",
        width: ModalWidth::Compact,
        description: detail,
        role: "alertdialog",
        close_icon: true,
        flash: None,
        body: form,
    })
}

pub(super) fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}
