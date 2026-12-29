use super::{fragment, Call, ContractError, Db, Error, Html, Result, Scope, Value};
use crate::{alert_agent, staff_choices, StaffChoice, StaffInlinePicker};
use bilibi_ui::{Attrs, Button, ButtonVariant, Field, Form, InputKind, Modal, PickerHit};

#[derive(Default)]
pub(super) struct Compose {
    selected: Option<StaffChoice>,
    editing: bool,
    query: String,
    page: i64,
    list_generation: u64,
    title: String,
    details: String,
    path: String,
    path_errors: Vec<String>,
    error: String,
}

impl Compose {
    pub(super) fn open() -> Self {
        Self {
            editing: true,
            page: 1,
            ..Default::default()
        }
    }
    async fn choices(&self, db: &Db, scope: &Scope) -> Result<(Vec<StaffChoice>, bool)> {
        let client = db.get().await?;
        alert_agent::colleagues(client, scope, &self.query, self.page).await
    }

    pub(super) async fn render(&self, db: &Db, scope: &Scope) -> Result<Html> {
        let (hits, more) = if self.editing {
            self.choices(db, scope).await?
        } else {
            (vec![], false)
        };
        let id = format!("alert-to-{}", self.list_generation);
        let mut picker = StaffInlinePicker {
            id: &id,
            label: "To",
            selected: self.selected.as_ref(),
            editable: true,
            editing: self.editing,
            query: &self.query,
            hits: &hits,
            open_event: "choose_recipient",
            search_event: "search_recipient",
            pick_event: "pick_recipient",
            clear_event: "choose_recipient",
            cancel_event: "cancel_recipient",
            status: Default::default(),
        }
        .inline();
        picker.placeholder = "Search by name".into();
        if self.selected.is_none() {
            picker.display = Html::text("Choose a colleague");
        }
        for (show, value, label) in [
            (more, "next", "Next matches"),
            (self.page > 1, "previous", "Previous matches"),
        ] {
            if show {
                picker.hits.push(PickerHit {
                    value: value.into(),
                    label: label.into(),
                    kind_label: String::new(),
                    instant: None,
                });
            }
        }
        let recipient = fragment(Html::render(&picker))?;
        let mut fields = fragment(Html::render(
            &Field::named("title")
                .id("alert-title")
                .value(&self.title)
                .label("Title")
                .attrs(Attrs {
                    maxlength: Some(alert_agent::TITLE_MAX.to_string()),
                    required: true,
                    ..Default::default()
                }),
        ))?;
        fields.push(&fragment(Html::render(
            &Field::named("details")
                .id("alert-details")
                .value(&self.details)
                .label("Details")
                .kind(InputKind::Textarea)
                .attrs(Attrs {
                    maxlength: Some(alert_agent::DETAILS_MAX.to_string()),
                    ..Default::default()
                }),
        ))?);
        fields.push(&fragment(Html::render(
            &Field::named("path")
                .id("alert-path")
                .value(&self.path)
                .label("Page link")
                .hint(if self.path_errors.is_empty() {
                    "Use a path such as /activities."
                } else {
                    ""
                })
                .errors(self.path_errors.clone()),
        ))?);
        if !self.error.is_empty() {
            fields.push(&fragment(Html::render(&bilibi_ui::Alert {
                kind: bilibi_ui::StatusKind::Error,
                body: Html::text(&self.error),
                ..Default::default()
            }))?);
        }
        let actions = fragment(Html::render(&Button {
            button_type: "submit",
            variant: ButtonVariant::Primary,
            body: Html::text("Send alert"),
            ..Default::default()
        }))?;
        let message = fragment(Html::render(&Form {
            id: "alert-form",
            event: "send_alert",
            body: fields,
            actions,
            ..Default::default()
        }))?;
        fragment(Html::render(&Modal {
            id: "alert-dialog",
            title: "Alert a colleague",
            cancel_event: "close_alert",
            close_icon: true,
            body: fragment(Html::render(&bilibi_ui::LivePanelStack {
                parts: &[recipient, message],
                panel_ids: &[],
            }))?,
            ..Default::default()
        }))
    }

    pub(super) async fn event(
        &mut self,
        contracts: &bilibi_agent_api::page::PageContracts,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<bool> {
        crate::alerts::own(scope)?;
        bilibi_authz::authorize_key(&**db.get().await?, scope, alert_agent::SEND).await?;
        let text = |k: &str| value[k].as_str().unwrap_or_default().trim();
        match text("type") {
            "choose_recipient" => {
                if self.editing {
                    self.list_generation += 1;
                }
                self.editing = true;
                self.query.clear();
                self.page = 1;
            }
            "cancel_recipient" => self.editing = false,
            "search_recipient" => {
                self.page = 1;
                self.query = text("staff[search]")
                    .chars()
                    .take(staff_choices::STAFF_SEARCH_MAX)
                    .collect()
            }
            "pick_recipient" => match text("record") {
                "next" => {
                    if self.choices(db, scope).await?.1 {
                        self.page += 1;
                    }
                    self.list_generation += 1;
                }
                "previous" => {
                    if self.page > 1 {
                        self.page -= 1;
                    }
                    self.list_generation += 1;
                }
                _ => {
                    let id = bilibi_ui::params::positive_id(value["record"].as_str())
                        .ok_or(Error::Invalid)?;
                    self.selected = self
                        .choices(db, scope)
                        .await?
                        .0
                        .into_iter()
                        .find(|c| c.id == id);
                    self.editing = self.selected.is_none();
                    if self.editing {
                        self.list_generation += 1;
                    }
                    self.error.clear();
                }
            },
            "send_alert" => {
                let mut draft = bilibi_ui::params::string_values_checked(value, 2048)
                    .map_err(Error::refused)?;
                self.title = draft.remove("title").unwrap_or_default();
                self.details = draft.remove("details").unwrap_or_default();
                self.path = draft.remove("path").unwrap_or_default();
                self.path_errors.clear();
                let Some(to) = self.selected.as_ref().filter(|_| !self.editing) else {
                    self.editing = true;
                    self.error = "Choose a colleague.".into();
                    return Ok(false);
                };
                let mut input = serde_json::json!({"user_id":to.id,"title":text("title"),"details":text("details")});
                if !text("path").is_empty() {
                    input["path"] = serde_json::json!(text("path"));
                }
                self.error = match contracts
                    .submit(
                        db,
                        &Call {
                            scope,
                            credential,
                            service: "core/user.pages",
                            event: "send_alert",
                            contract: alert_agent::ALERT_COLLEAGUE,
                        },
                        input,
                    )
                    .await
                {
                    Ok(_) => return Ok(true),
                    Err(ContractError::Backend(Error::Refused(message))) => message,
                    Err(ContractError::InvalidInput(fields)) => {
                        let mut sentences = Vec::new();
                        for (field, messages) in fields {
                            let label = match field.as_str() {
                                "title" => "Title",
                                "details" => "Details",
                                "path" => {
                                    self.path_errors
                                        .push("Enter a page link such as /activities.".into());
                                    continue;
                                }
                                _ => {
                                    sentences.push("Choose an active colleague.".into());
                                    continue;
                                }
                            };
                            for message in messages {
                                sentences.push(bilibi_ui::error_sentence(label, &message));
                            }
                        }
                        sentences.join(" ")
                    }
                    Err(e) => return Err(super::contract_error(e)),
                };
            }
            _ => return Err(Error::Invalid),
        }
        Ok(false)
    }
}
