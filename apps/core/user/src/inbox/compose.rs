use super::{fragment, Call, ContractError, Db, Error, Html, Result, Scope, Value};
use crate::{alert_agent, staff_choices, StaffChoice, StaffInlinePicker};
use bilibi_ui::{Attrs, Button, ButtonVariant, Field, Form, InputKind, Modal};

#[derive(Default)]
pub(super) struct Compose {
    selected: Option<StaffChoice>,
    editing: bool,
    query: String,
    error: String,
}

impl Compose {
    pub(super) fn has_recipient(&self) -> bool {
        self.selected.is_some()
    }
    pub(super) fn open() -> Self {
        Self {
            editing: true,
            ..Default::default()
        }
    }
    async fn choices(&self, db: &Db, scope: &Scope) -> Result<Vec<StaffChoice>> {
        let client = db.get().await?;
        crate::alerts::own(scope)?;
        bilibi_authz::authorize_key(&**client, scope, alert_agent::SEND).await?;
        staff_choices::search_live_staff(&**client, scope.tenant(), &self.query, None).await
    }

    pub(super) async fn render(&self, db: &Db, scope: &Scope) -> Result<Html> {
        let hits = if self.editing {
            self.choices(db, scope).await?
        } else {
            vec![]
        };
        let mut picker = StaffInlinePicker {
            id: "alert-to",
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
        let mut body = fragment(Html::render(&picker))?;
        let mut fields = fragment(Html::render(
            &Field::named("title")
                .id("alert-title")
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
                .label("Page link")
                .hint("Use a path such as /activities."),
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
        body.push(&fragment(Html::render(&Form {
            id: "alert-form",
            event: "send_alert",
            body: fields,
            actions,
            ..Default::default()
        }))?);
        fragment(Html::render(&Modal {
            id: "alert-dialog",
            title: "Alert a colleague",
            cancel_event: "close_alert",
            close_icon: true,
            body,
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
                self.editing = true;
                self.query.clear();
            }
            "cancel_recipient" => self.editing = false,
            "search_recipient" => {
                self.query = text("staff[search]")
                    .chars()
                    .take(staff_choices::STAFF_SEARCH_MAX)
                    .collect()
            }
            "pick_recipient" => {
                let id = bilibi_ui::params::positive_id(value["record"].as_str())
                    .ok_or(Error::Invalid)?;
                self.selected = self
                    .choices(db, scope)
                    .await?
                    .into_iter()
                    .find(|c| c.id == id);
                self.editing = self.selected.is_none();
                self.error.clear();
            }
            "send_alert" => {
                let Some(to) = self.selected.as_ref().filter(|_| !self.editing) else {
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
                        fields.into_values().flatten().collect::<Vec<_>>().join(" ")
                    }
                    Err(e) => return Err(super::contract_error(e)),
                };
            }
            _ => return Err(Error::Invalid),
        }
        Ok(false)
    }
}
