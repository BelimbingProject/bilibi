//! `/settings/ownership`: the two-person installation ownership review.
use super::*;
use crate::{OwnershipError, OwnershipState, OFFER_MINUTES};
use bilibi_agent_api::page::Call;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState},
    Alert, Button, ButtonVariant, Card, Form, Header, ProofMethod, RecordPicker, StatusKind,
    StepUpSlot,
};

const ACCOUNT: bilibi_ui::NamedKind<'static> = bilibi_ui::NamedKind {
    kind: "core/user",
    prefix: "account",
    label: "Account",
    page: Some("/users"),
};

#[derive(Template)]
#[template(path = "ownership.html")]
struct View {
    flash: Html,
    header: Html,
    current: bilibi_ui::SettingsTab,
    show_ownership: bool,
    heading: &'static str,
    subheading: &'static str,
    card: Html,
}

pub(crate) struct Ownership {
    pages: Pages,
    query: String,
    selected: Option<(i64, String)>,
    flash: Flash,
    step_up_error: String,
}

fn review_id(value: &Value) -> Result<i64> {
    value
        .get("ownership_id")
        .and_then(Value::as_str)
        .and_then(|id| id.parse().ok())
        .ok_or(Error::Invalid)
}

impl Ownership {
    pub(crate) fn new(pages: Pages) -> Self {
        Self {
            pages,
            query: String::new(),
            selected: None,
            flash: Flash::default(),
            step_up_error: String::new(),
        }
    }

    async fn code(&self, scope: &Scope, id: &str, key: &str) -> Result<Html> {
        let prompt = self
            .pages
            .users
            .step_up
            .inline_prompt(scope, &[key], "/settings/ownership")
            .await?;
        let slot = match prompt {
            bilibi_step_up::InlinePrompt::Hidden => StepUpSlot::Hidden,
            bilibi_step_up::InlinePrompt::Unavailable => StepUpSlot::Unavailable,
            bilibi_step_up::InlinePrompt::Setup { href } => StepUpSlot::Setup { href },
            bilibi_step_up::InlinePrompt::Code { methods } => StepUpSlot::Code {
                methods: methods
                    .iter()
                    .map(|method| {
                        ProofMethod::new(
                            method.id,
                            method.label,
                            method.code_length,
                            method.numeric,
                        )
                    })
                    .collect(),
            },
        };
        slot.render(id, &self.step_up_error)
            .map_err(|_| Error::Internal)
    }

    async fn body(&self, db: &Db, scope: &Scope, state: &OwnershipState) -> Result<Html> {
        let mut body = Html::EMPTY;
        if let Some(offer) = &state.offer {
            if offer.to_user == scope.user() {
                body.push(&render(&Alert {
                    kind: StatusKind::Warning,
                    body: Html::text(&format!(
                        "{} offered you installation ownership. The offer expires {} minutes after it was made.",
                        offer.from_name, OFFER_MINUTES
                    )),
                    ..Default::default()
                })?);
                let mut accept_body = render(
                    &bilibi_ui::Field::named("ownership_id")
                        .kind(bilibi_ui::InputKind::Hidden)
                        .value(offer.id.to_string()),
                )?;
                accept_body.push(
                    &self
                        .code(scope, "ownership-accept-step-up", crate::ownership::ACCEPT)
                        .await?,
                );
                body.push(
                    &Form {
                        id: "ownership-response-form",
                        event: "request_accept_ownership",
                        body: accept_body,
                        actions: render(&Button {
                            id: "ownership-accept",
                            button_type: "submit",
                            variant: ButtonVariant::Primary,
                            body: Html::text("Accept ownership"),
                            ..Default::default()
                        })?,
                        ..Default::default()
                    }
                    .posting(scope.csrf.as_str())
                    .map_err(|_| Error::Internal)?,
                );
            } else {
                body.push(&render(&Alert {
                    kind: StatusKind::Info,
                    body: Html::text(&format!(
                        "Waiting for {} to accept. The offer expires {} minutes after it was made.",
                        offer.to_name, OFFER_MINUTES
                    )),
                    ..Default::default()
                })?);
            }
        } else if state.is_owner {
            let hits = if self.selected.is_none() && !self.query.trim().is_empty() {
                self.pages
                    .users
                    .ownership_candidates(db, scope, &self.query)
                    .await
                    .map_err(|error| match error {
                        OwnershipError::Access(error) => error,
                        _ => Error::Forbidden,
                    })?
                    .into_iter()
                    .map(|choice| (choice.id, choice.name))
                    .collect()
            } else {
                Vec::new()
            };
            let picker = RecordPicker::named(
                ACCOUNT,
                "ownership-target",
                "ownership",
                "target",
                "New owner",
                &self.query,
                &hits,
                self.selected
                    .as_ref()
                    .map(|(id, name)| (*id, name.as_str())),
                ("pick_ownership_target", "change_ownership_target"),
                Vec::new(),
            );
            let mut offer_body = render(&picker)?;
            offer_body.push(
                &self
                    .code(scope, "ownership-offer-step-up", crate::ownership::START)
                    .await?,
            );
            let form = Form {
                id: "ownership-offer-form",
                event: "search_ownership_target",
                change: true,
                body: offer_body,
                actions: render(&Button {
                    id: "ownership-offer",
                    button_type: "submit",
                    variant: ButtonVariant::Primary,
                    disabled: self.selected.is_none(),
                    body: Html::text("Offer ownership"),
                    ..Default::default()
                })?,
                ..Default::default()
            }
            .submit_event_posting("request_offer_ownership", scope.csrf.as_str())
            .map_err(|_| Error::Internal)?;
            body.push(&form);
            body.push(&render(&Alert {
                kind: StatusKind::Warning,
                body: Html::text("The new owner will control releases, release trust and every owner-only setting. Your account and roles stay unchanged."),
                ..Default::default()
            })?);
        } else {
            body.push(&render(&Alert {
                kind: StatusKind::Info,
                body: Html::text("Only the installation owner can offer ownership. If they name you, the offer appears here for you to accept."),
                ..Default::default()
            })?);
        }
        Ok(body)
    }

    fn failure(&mut self, error: OwnershipError, field_posted: bool) -> Result<()> {
        match error {
            OwnershipError::Access(Error::Unauthorized) => return Err(Error::Unauthorized),
            OwnershipError::Access(Error::StepUpRequired { reason, .. }) => {
                self.step_up_error = bilibi_step_up::inline_refusal(reason, field_posted).to_owned();
            }
            OwnershipError::Expired => self.flash.error("That ownership offer expired. The installation owner did not change."),
            OwnershipError::Unavailable => self.flash.error("That ownership offer is no longer waiting. The installation owner did not change."),
            OwnershipError::Pending => self.flash.error("Another ownership offer is still waiting."),
            OwnershipError::Target => self.flash.error("Choose another active staff account in the operator tenant."),
            OwnershipError::BrowserOnly | OwnershipError::Access(Error::Forbidden) => self.flash.error("Only a direct browser session of the current owner or named recipient can do that."),
            OwnershipError::Access(error) => return Err(error),
        }
        Ok(())
    }

    async fn view(&self, db: &Db, scope: &Scope) -> Result<LiveBody> {
        let state = self.pages.users.ownership_state(db, scope).await?;
        let card = render(&Card {
            id: "ownership-card",
            title: "Installation owner",
            in_section: true,
            body: self.body(db, scope, &state).await?,
            ..Default::default()
        })?;
        Ok(LiveBody {
            html: View {
                flash: render(&bilibi_ui::FlashGroup {
                    id: "flash-group",
                    flash: self.flash.map(),
                })?,
                header: render(&Header {
                    title: Html::text("My settings"),
                    ..Default::default()
                })?,
                current: bilibi_ui::SettingsTab::Ownership,
                show_ownership: state.is_owner || state.offer.is_some(),
                heading: "Installation ownership",
                subheading: "The installation owner has the highest authority on this server.",
                card,
            }
            .render()
            .map_err(|_| Error::Internal)?,
            ..Default::default()
        })
    }
}

impl LiveState<Scope, Error> for Ownership {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(value) = request.input {
                match event(value)? {
                    "clear-flash" => self.flash.dismiss(value.get("key").and_then(Value::as_str)),
                    "search_ownership_target" => {
                        self.query = value
                            .get("ownership[target_search]")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                    }
                    "pick_ownership_target" => {
                        let id = value
                            .get("record")
                            .and_then(Value::as_str)
                            .and_then(|record| ACCOUNT.picked(record))
                            .ok_or(Error::Invalid)?;
                        let name = self
                            .pages
                            .users
                            .ownership_candidates(request.db, request.scope, &self.query)
                            .await
                            .map_err(|_| Error::Forbidden)?
                            .into_iter()
                            .find(|choice| choice.id == id)
                            .ok_or(Error::Invalid)?
                            .name;
                        self.selected = Some((id, name));
                        self.query.clear();
                    }
                    "change_ownership_target" => self.selected = None,
                    "request_offer_ownership" => {
                        let target = self.selected.as_ref().cloned().ok_or(Error::Invalid)?;
                        let post = bilibi_ui::StepUpCode::posted(value);
                        let scope =
                            bilibi_step_up::present_inline(request.scope, post.code, post.method);
                        self.step_up_error.clear();
                        let call = Call {
                            scope: &scope,
                            credential: request.credential,
                            service: "core/user.pages",
                            event: "request_offer_ownership",
                            contract: crate::ownership::START,
                        };
                        match self
                            .pages
                            .contracts
                            .submit(request.db, &call, serde_json::json!({"user_id": target.0}))
                            .await
                        {
                            Ok(_) => {
                                self.selected = None;
                                self.flash.success(
                                    "Ownership offered. The named person has 15 minutes to accept.",
                                );
                            }
                            Err(error) => self.failure(
                                crate::ownership_agent::page_error(error),
                                post.field_posted,
                            )?,
                        }
                    }
                    "request_accept_ownership" => {
                        let id = review_id(value)?;
                        let post = bilibi_ui::StepUpCode::posted(value);
                        let scope =
                            bilibi_step_up::present_inline(request.scope, post.code, post.method);
                        self.step_up_error.clear();
                        if let Err(error) = self
                            .pages
                            .users
                            .review_acceptance(request.db, request.scope, id)
                            .await
                        {
                            self.failure(error, post.field_posted)?;
                        } else {
                            let call = Call {
                                scope: &scope,
                                credential: request.credential,
                                service: "core/user.pages",
                                event: "request_accept_ownership",
                                contract: crate::ownership::ACCEPT,
                            };
                            match self
                                .pages
                                .contracts
                                .submit(request.db, &call, serde_json::json!({"offer_id": id}))
                                .await
                            {
                                Ok(_) => {
                                    self.flash.success("You are now the installation owner.");
                                }
                                Err(error) => self.failure(
                                    crate::ownership_agent::page_error(error),
                                    post.field_posted,
                                )?,
                            }
                        }
                    }
                    _ => return Err(Error::Invalid),
                }
            }
            self.view(request.db, request.scope).await
        })
    }
}
