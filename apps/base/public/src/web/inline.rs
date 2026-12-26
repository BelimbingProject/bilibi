//! Read-first inline facts (`InlineEdit`, `Toggle`) and the logo modal for an
//! existing public site on `/public-site`.
use super::{fields, render, SiteDraft, SitePage, DENIED};
use crate::{operations::SITE_SET, sites::Site};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    error_sentence, forbidden, params, stale_record, Button, ButtonVariant, Cluster, CommitStatus,
    CopyButton, EmptyState, ErrorSummary, Fact, Facts, Field, Form, Html, InlineEdit, InlineField,
    InputKind, Modal, StatusKind, Toggle,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default)]
pub(super) struct LogoDraft {
    pub has_logo: bool,
    pub remove_logo: bool,
    pub staged_logo: Option<i64>,
    pub staged_name: String,
    pub version: i64,
    pub errors: BTreeMap<String, Vec<String>>,
}

impl SitePage {
    pub(super) fn site_facts(
        &self,
        site: Option<&Site>,
        origin: Option<&str>,
        can_manage: bool,
    ) -> Result<Html> {
        let Some(site) = site else {
            let mut empty = EmptyState::missing(
                "No public site yet",
                if can_manage {
                    "Set the address and title, then add a hostname and turn the site on."
                } else {
                    "Someone who manages the public site can set one."
                },
            )
            .id("public-site-empty");
            if can_manage {
                empty = empty.action(render(Button {
                    id: "public-site-edit",
                    event: "edit_site",
                    button_type: "button",
                    variant: ButtonVariant::Primary,
                    body: Html::text("Set up"),
                    ..Button::default()
                })?);
            }
            return render(empty);
        };
        let origin_value = match (origin, site.enabled, site.primary()) {
            (Some(origin), _, _) => render(Cluster {
                parts: vec![
                    Html::text(origin),
                    render(CopyButton {
                        id: "public-site-origin-copy",
                        text: origin,
                        label: "Copy address",
                    })?,
                ],
            })?,
            (None, false, Some(_)) => Html::text("Turn the site on to use the primary hostname."),
            (None, _, Some(_)) => Html::text("This installation has no public listener yet."),
            (None, _, None) => Html::text("Add a hostname below."),
        };
        let mut title_field =
            InlineField::new("public-site-title", "title", "Edit site title", &site.title)
                .version(site.version)
                .status(self.statuses.get("title"));
        title_field.save_event = "save_site_field".into();
        title_field.editable = can_manage;

        let mut address_field = InlineField::new(
            "public-site-address",
            "address",
            "Edit site address",
            &site.address,
        )
        .version(site.version)
        .status(self.statuses.get("address"));
        address_field.save_event = "save_site_field".into();
        address_field.editable = can_manage;

        let has_logo = site.logo_asset_id.is_some();
        let mut logo_parts = vec![Html::text(if has_logo { "Uploaded" } else { "None" })];
        if can_manage {
            logo_parts.push(render(Button {
                id: "public-site-logo-open",
                event: "open_logo",
                button_type: "button",
                body: Html::text(if has_logo {
                    "Replace logo"
                } else {
                    "Upload logo"
                }),
                ..Button::default()
            })?);
        }
        render(Facts {
            id: "public-site-facts",
            items: vec![
                Fact {
                    title: "Opens at",
                    id: "public-site-origin",
                    value: origin_value,
                },
                Fact {
                    title: fields::TITLE.label,
                    id: "public-site-title-value",
                    value: render(InlineEdit { field: title_field })?,
                },
                Fact {
                    title: fields::ADDRESS.label,
                    id: "public-site-address-value",
                    value: render(InlineEdit {
                        field: address_field,
                    })?,
                },
                Fact {
                    title: "Public site",
                    id: "public-site-enabled-value",
                    value: render(Toggle {
                        on: site.enabled,
                        label: "Public site",
                        id: "public-site-enabled",
                        event: "toggle_site",
                        name: "enabled",
                        value: if site.enabled { "false" } else { "true" },
                        disabled: !can_manage,
                    })?,
                },
                Fact {
                    title: "Logo",
                    id: "public-site-logo-value",
                    value: render(Cluster { parts: logo_parts })?,
                },
            ],
        })
    }

    pub(super) fn logo_modal(&self) -> Result<Html> {
        let Some(draft) = &self.logo else {
            return Ok(Html::EMPTY);
        };
        let mut body = Html::EMPTY;
        if !draft.errors.is_empty() {
            let mut summary = ErrorSummary::new("public-site-logo-errors");
            for msgs in draft.errors.values() {
                for msg in msgs {
                    summary.push("public-site-logo", error_sentence("Logo", msg));
                }
            }
            body.push(&render(summary)?);
        }
        body.push(
            &Html::render(
                &self
                    .uploads
                    .input("logo", "public-site-logo")
                    .label("Logo")
                    .hint("PNG, JPEG, GIF or WebP image."),
            )
            .unwrap_or(Html::EMPTY),
        );
        if !draft.staged_name.is_empty() {
            body.push(&Html::text(&format!(
                "{} is ready. Save to apply it.",
                draft.staged_name
            )));
        }
        body.push(&render(Button {
            id: "public-site-logo-use",
            button_type: "button",
            event: "store_logo",
            working: "Storing…",
            body: Html::text("Use this image"),
            ..Button::default()
        })?);
        if draft.has_logo {
            body.push(&render(
                Field::in_form("logo", "remove_logo")
                    .id("public-site-remove-logo")
                    .kind(InputKind::Checkbox)
                    .label("Remove the logo")
                    .value("true")
                    .checked(draft.remove_logo),
            )?);
        }
        let mut actions = render(Button {
            id: "public-site-logo-save",
            button_type: "submit",
            variant: ButtonVariant::Primary,
            working: "Saving…",
            body: Html::text("Save"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            id: "public-site-logo-cancel",
            button_type: "button",
            event: "cancel_logo",
            body: Html::text("Cancel"),
            ..Button::default()
        })?);
        let form = Form {
            id: "public-site-logo-form",
            event: "refresh_logo",
            change: true,
            body,
            actions,
            ..Form::default()
        }
        .submit_event("save_logo")
        .map_err(|_| Error::Internal)?;
        render(Modal {
            id: "public-site-logo-modal",
            title: "Site logo",
            cancel_event: "cancel_logo",
            close_icon: true,
            body: form,
            ..Modal::default()
        })
    }

    pub(super) async fn handle_inline(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        kind: &str,
        value: &Value,
    ) -> Result<bool> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        match kind {
            "save_site_field" => {
                let field = get("field").ok_or(Error::Invalid)?;
                let label = match field {
                    "title" => fields::TITLE.label,
                    "address" => fields::ADDRESS.label,
                    _ => return Err(Error::Invalid),
                };
                let submitted = get("value").ok_or(Error::Invalid)?;
                let version = get("version")
                    .and_then(|v| v.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                let Some(site) = self.site(db, scope).await?.0 else {
                    return Err(Error::NotFound);
                };
                let input = json!({
                    "address": if field == "address" { submitted } else { &site.address },
                    "title": if field == "title" { submitted } else { &site.title },
                    "enabled": site.enabled,
                    "version": version,
                });
                match self
                    .submit(db, scope, credential, "save_site_field", SITE_SET, input)
                    .await?
                {
                    Some(Ok(())) => {
                        self.statuses.put(field, CommitStatus::Saved);
                        self.flash(StatusKind::Success, "Public site saved.");
                    }
                    Some(Err(errors)) => {
                        let status = if errors.contains_key("version") {
                            CommitStatus::Error(stale_record().into())
                        } else {
                            let reasons: Vec<&str> = errors
                                .get(field)
                                .into_iter()
                                .flatten()
                                .map(String::as_str)
                                .collect();
                            CommitStatus::refusal(label, submitted, &reasons)
                        };
                        self.statuses.put(field, status);
                    }
                    None => {}
                }
            }
            "toggle_site" => {
                let enabled = get("enabled")
                    .and_then(|value| value.parse::<bool>().ok())
                    .ok_or(Error::Invalid)?;
                let Some(site) = self.site(db, scope).await?.0 else {
                    return Err(Error::NotFound);
                };
                let input = json!({
                    "address": site.address,
                    "title": site.title,
                    "enabled": enabled,
                    "version": site.version,
                });
                match self
                    .submit(db, scope, credential, "toggle_site", SITE_SET, input)
                    .await?
                {
                    Some(Ok(())) => self.flash(StatusKind::Success, "Public site saved."),
                    Some(Err(_)) => self.flash(StatusKind::Error, stale_record()),
                    None => {}
                }
            }
            "open_logo" => {
                if !self.can_manage(db, scope).await? {
                    self.flash(StatusKind::Error, forbidden(DENIED));
                    return Ok(true);
                }
                if let Some(site) = self.site(db, scope).await?.0 {
                    self.logo = Some(LogoDraft {
                        has_logo: site.logo_asset_id.is_some(),
                        version: site.version,
                        ..LogoDraft::default()
                    });
                }
            }
            "cancel_logo" => {
                self.logo = None;
                self.uploads.clear("logo");
            }
            "refresh_logo" => {
                let posted = params::form_values_checked(value, "logo", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                if let Some(draft) = &mut self.logo {
                    draft.remove_logo = posted.get("remove_logo").is_some_and(|v| v == "true");
                }
            }
            "store_logo" if self.logo.is_some() => {
                if !self.can_manage(db, scope).await? {
                    self.flash(StatusKind::Error, forbidden(DENIED));
                    return Ok(true);
                }
                let mut logo = self.logo.take().unwrap_or_default();
                let mut shim = SiteDraft {
                    staged_logo: logo.staged_logo,
                    staged_name: logo.staged_name.clone(),
                    remove_logo: logo.remove_logo,
                    ..SiteDraft::default()
                };
                self.store_logo(db, scope, &mut shim).await?;
                logo.staged_logo = shim.staged_logo;
                logo.staged_name = shim.staged_name;
                logo.remove_logo = shim.remove_logo;
                logo.errors = shim.errors;
                self.logo = Some(logo);
            }
            "save_logo" => {
                let Some(mut logo) = self.logo.clone() else {
                    return Ok(true);
                };
                let posted = params::form_values_checked(value, "logo", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                if !posted.is_empty() {
                    logo.remove_logo = posted.get("remove_logo").is_some_and(|v| v == "true");
                }
                let Some(site) = self.site(db, scope).await?.0 else {
                    return Err(Error::NotFound);
                };
                let mut input = json!({
                    "address": site.address,
                    "title": site.title,
                    "enabled": site.enabled,
                    "version": logo.version,
                });
                if logo.remove_logo {
                    input["remove_logo"] = json!(true);
                } else if let Some(asset) = logo.staged_logo {
                    input["logo_asset_id"] = json!(asset);
                }
                match self
                    .submit(db, scope, credential, "save_logo", SITE_SET, input)
                    .await?
                {
                    Some(Ok(())) => {
                        self.logo = None;
                        self.uploads.clear("logo");
                        self.flash(StatusKind::Success, "Public site saved.");
                    }
                    Some(Err(errors)) => {
                        logo.errors = errors;
                        self.logo = Some(logo);
                    }
                    None => {}
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
