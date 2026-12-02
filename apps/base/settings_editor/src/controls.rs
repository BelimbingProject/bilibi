//! Askama fragments and value controls for `/system/settings`.
use crate::{
    access,
    form::{self, Field, Plan},
    web::{Core, Picked, GLOBAL, GLOBAL_LABEL, IMAGE_UPLOAD, TENANT, TENANT_LABEL},
    ImageSetting, COMPANY_MANAGE,
};
use askama::Template;
use bilibi_database::{Error, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_settings::ValueType;
use bilibi_step_up::StepUp;
use bilibi_tenancy::{OrganisationSearch, Scope};
use bilibi_ui::{
    choices,
    forms::{Field as Control, InputKind},
    Alert, Button, ButtonVariant, Choice, CommitStatus, ConfirmDialog, EmptyState, FilterToolbar,
    FlashMap, FlexRow, Form, Html, IdentityImage, InlineForm, ListState, ProofInput, ProofMethod,
    SecretInput, StatusKind, StepUpGate, ToolbarControl, Uploads, SECRET_MASK,
};
use serde_json::Value;
use std::collections::BTreeSet;
use tokio_postgres::GenericClient;

pub(super) fn displayed(field: &Field, image: bool) -> String {
    if image {
        return if field.value.as_i64().is_some() {
            "Image uploaded".into()
        } else {
            "Not set".into()
        };
    }
    if field.encrypted() {
        if field.stored_secret {
            SECRET_MASK.into()
        } else {
            "Not set".into()
        }
    } else {
        match field.value {
            Value::Bool(true) => "Yes".into(),
            Value::Bool(false) => "No".into(),
            _ => {
                let text = form::input_value(field);
                if text.is_empty() {
                    "Not set".into()
                } else {
                    text
                }
            }
        }
    }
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
                .value(
                    draft
                        .map(str::to_owned)
                        .unwrap_or_else(|| form::input_value(field)),
                )
                .wrapper_class("mb-0"),
        )
    } else if field.encrypted() {
        let mut secret = SecretInput::new(id, name, field.editor.label)
            .autocomplete("off")
            .wrapper_class("mb-0");
        if field.stored_secret {
            secret = secret.stored();
            if can_reveal && field.revealable() {
                secret = secret.stored_reveal("request_secret_reveal", field.key);
            }
        }
        if !keyed {
            secret = secret.readonly();
        }
        render(secret)
    } else {
        render(
            Control::named(name)
                .id(id)
                .label(field.editor.label)
                .value(
                    draft
                        .map(str::to_owned)
                        .unwrap_or_else(|| form::input_value(field)),
                )
                .hint("Clear this field to use the inherited value.")
                .autocomplete("off")
                .wrapper_class("mb-0"),
        )
    }
}

pub(super) async fn render_proof(
    step_up: &StepUp,
    scope: &Scope,
    flash: Option<&(StatusKind, String)>,
    input: &Value,
) -> Result<String> {
    let methods = step_up
        .enrolled_methods(scope)
        .await?
        .into_iter()
        .map(|m| ProofMethod::new(m.id, m.label, m.code_length, m.numeric))
        .collect::<Vec<_>>();
    let enrolled = !methods.is_empty();
    let impersonating = scope.impersonator().is_some();
    let setup_href = if enrolled || impersonating {
        String::new()
    } else {
        step_up
            .prompt(scope, "/system/settings")
            .await
            .unwrap_or_default()
    };
    let mut step = bilibi_ui::StepUp::new(enrolled, setup_href).impersonating(impersonating);
    step.code = render(ProofInput::new("settings-action-code", "code", methods))?;
    step.actions = render(Button {
        button_type: "submit",
        variant: ButtonVariant::Primary,
        body: Html::text("Confirm"),
        ..Button::default()
    })?;
    step.secondary_actions = render(Button {
        button_type: "button",
        event: "cancel_setting",
        body: Html::text("Cancel"),
        ..Button::default()
    })?;
    let mut body = Html::EMPTY;
    if let Some((kind, message)) = flash {
        body.push(&render(Alert {
            kind: *kind,
            body: Html::text(message),
            ..Default::default()
        })?);
    }
    body.push(&render(step)?);
    let form = render(Form {
        id: "settings-action-proof",
        event: input["type"].as_str().ok_or(Error::Internal)?,
        body,
        ..Default::default()
    })?;
    let gate =
        StepUpGate::action("Settings", "Security check", form).map_err(|_| Error::Internal)?;
    Ok(render(gate)?.to_string())
}

#[derive(Template)]
#[template(path = "settings.html")]
pub(super) struct SettingsView<'a> {
    pub flash: FlashMap<'a>,
    pub header: Html,
    pub scopes: Html,
    pub table: Html,
    pub toolbar: Html,
    pub pagination: Html,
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
    pub editing: bool,
    pub compact: bool,
    pub image: Option<&'static ImageSetting>,
    pub can_reveal: bool,
    pub keyed: bool,
    pub draft: Option<&'a str>,
    pub row_status: &'a CommitStatus,
    pub applies_to: String,
}

pub(super) async fn build_row(
    client: &(impl GenericClient + Sync),
    core: &Core,
    scope: &Scope,
    uploads: &Uploads,
    args: RowArgs<'_>,
) -> Result<FlexRow> {
    let field = args.field;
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
        control(field, args.can_reveal, args.keyed, args.draft)?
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
    body.push(&render(
        Control::named("key")
            .kind(InputKind::Hidden)
            .value(field.key),
    )?);
    let editor = render(Form {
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
    })?;
    let cell = render(InlineForm {
        compact: args.compact,
        id: format!("value-{}", field.dom()),
        key: field.key.into(),
        label: field.editor.label.into(),
        value: displayed(field, args.image.is_some()),
        hint: if field.overridden {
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
                        "Ask an administrator for access to a company.",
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

pub(super) fn restore_dialog(picked: &Picked, pending_restore: Option<&[String]>) -> Result<Html> {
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
    render(ConfirmDialog {
        id: "restore-defaults-confirm",
        consequence: &consequence,
        detail: "Each setting returns to its inherited value or default. This cannot be undone.",
        confirm: "Restore",
        working: "Restoring…",
        confirm_event: "restore_defaults",
        cancel_event: "cancel_restore",
    })
}

pub(super) fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}
