//! `/ai/confirm/{confirm}`: focused standalone browser page where the signed-in
//! account holder enters one 2FA code to confirm an AI request (turning on
//! "Save without asking me", or satisfying a Base Step-up check the AI hit).
//!
//! No credential enters the URL. Only the owning signed-in human session while
//! the connection's browser-session switch stays live may confirm; the AI is
//! woken via `core.agent.confirm.status` as soon as the person confirms or
//! cancels.
use crate::{
    confirmations::{valid_confirm_id, Confirmation},
    web::{html, instant, Instant, Pages},
    OAuthError,
};
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState},
    Alert, Button, ButtonVariant, EmptyState, Html, ProofInput, ProofMethod, StatusKind, StepUp,
};
use serde::Deserialize;
use std::collections::HashMap;

pub(crate) const CONFIRM_TITLE: &str = "Confirm AI action with 2FA";

pub(crate) struct ConfirmPage {
    pages: Pages,
    id: String,
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ConfirmEvent {
    Confirm {
        #[serde(default)]
        code: String,
    },
    Cancel,
}

#[derive(Template)]
#[template(path = "confirm.html")]
struct ConfirmView<'a> {
    title: &'a str,
    subtitle: String,
    connections: Html,
    app_name: &'a str,
    is_auto_save: bool,
    until: Option<Instant>,
    operation_label: String,
    step_up_tenant_name: Option<&'a str>,
    status: &'a str,
    error: Html,
    step_up: Option<StepUp>,
    ended: Html,
}

impl ConfirmPage {
    pub(crate) fn new(pages: Pages, path: &HashMap<String, String>) -> Result<Self> {
        let id = path
            .get("confirm")
            .filter(|id| valid_confirm_id(id))
            .cloned()
            .ok_or(Error::NotFound)?;
        Ok(Self {
            pages,
            id,
            error: None,
        })
    }

    pub(crate) async fn view(&self, db: &Db, scope: &Scope) -> Result<String> {
        let conf = match self
            .pages
            .access
            .load_confirmation(db, scope, &self.id)
            .await
        {
            Ok(conf) => conf,
            Err(OAuthError::NotFound) => return Err(Error::NotFound),
            Err(OAuthError::AccessDenied) => return Err(Error::Forbidden),
            Err(OAuthError::Other(error)) => return Err(error),
            Err(_) => return Err(Error::Forbidden),
        };
        self.render(db, scope, &conf).await
    }

    async fn render(&self, db: &Db, scope: &Scope, conf: &Confirmation) -> Result<String> {
        let display = {
            let client = db.get().await?;
            self.pages.display(&**client, scope).await?
        };
        let is_auto_save = conf.kind == "save_without_asking";
        let until = conf
            .save_without_asking_until
            .map(|at| instant(&display, "ai-confirm-until".to_owned(), at))
            .transpose()?;
        let operation_label = self
            .pages
            .step_up
            .operation_label(&conf.operation)
            .unwrap_or(&conf.operation)
            .to_owned();
        let connections = Html::render(&Button {
            id: "ai-confirm-connections",
            href: "/settings/ai-connections",
            body: Html::text("AI connections"),
            ..Button::default()
        })
        .map_err(|_| Error::Internal)?;
        let (title, subtitle) = if !conf.pending() {
            (
                if is_auto_save {
                    "Save without asking me request"
                } else {
                    "2FA request from AI"
                },
                format!("Requested by {}.", conf.app_name),
            )
        } else if is_auto_save {
            (
                "Allow AI to save without asking?",
                format!(
                    "{} asked to save changes right after its dry run without showing a review card first.",
                    conf.app_name
                ),
            )
        } else {
            (
                "Confirm 2FA for AI",
                format!(
                    "{} needs your 2FA code to continue ({operation_label}).",
                    conf.app_name
                ),
            )
        };
        let error = match &self.error {
            Some(message) => Html::render(&Alert {
                kind: StatusKind::Error,
                id: "ai-confirm-error",
                class: "mb-3",
                body: Html::text(message),
            })
            .map_err(|_| Error::Internal)?,
            None => Html::EMPTY,
        };
        let (step_up, ended) = if conf.pending() {
            let methods: Vec<ProofMethod> = self
                .pages
                .access
                .confirmation_enrolled_methods(db, scope, conf)
                .await?
                .into_iter()
                .map(|m| ProofMethod::new(m.id, m.label, m.code_length, m.numeric))
                .collect();
            let code = Html::render(&ProofInput::new("ai-confirm-code", "code", methods.clone()))
                .map_err(|_| Error::Internal)?;
            let cancel = Html::render(&Button {
                id: "ai-confirm-cancel",
                button_type: "button",
                event: "cancel",
                body: Html::text("Cancel"),
                ..Button::default()
            })
            .map_err(|_| Error::Internal)?;
            let confirm = Html::render(&Button {
                id: "ai-confirm-submit",
                button_type: "submit",
                variant: ButtonVariant::Primary,
                working: "Checking…",
                body: Html::text(if is_auto_save {
                    "Turn on with 2FA"
                } else {
                    "Confirm with 2FA"
                }),
                ..Button::default()
            })
            .map_err(|_| Error::Internal)?;
            let return_to = format!("/ai/confirm/{}", conf.id);
            let mut step = StepUp::new(!methods.is_empty(), return_to);
            step.code = code;
            step.actions = confirm;
            step.secondary_actions = cancel;
            (Some(step), Html::EMPTY)
        } else {
            let (heading, detail) = match conf.status.as_str() {
                "confirmed" if is_auto_save => (
                    "Save without asking me is on",
                    format!(
                        "{} can now save changes without a review card, and your 2FA window is open for this connection. Return to {} to continue.",
                        conf.app_name, conf.app_name
                    ),
                ),
                "confirmed" => (
                    "2FA confirmed",
                    format!(
                        "Your 2FA window is now open for {}. Return to {} to continue.",
                        conf.app_name, conf.app_name
                    ),
                ),
                "expired" => (
                    "Link expired",
                    "This confirmation link expired before it was used. Nothing changed. Ask your AI app for a new link if you still want to proceed.".to_owned(),
                ),
                _ => (
                    "Confirmation cancelled",
                    "This confirmation was cancelled or its AI connection was switched off. Nothing changed.".to_owned(),
                ),
            };
            let state = Html::render(&EmptyState::missing(heading, &detail).id("ai-confirm-ended"))
                .map_err(|_| Error::Internal)?;
            (None, state)
        };
        html(ConfirmView {
            title,
            subtitle,
            connections,
            app_name: &conf.app_name,
            is_auto_save,
            until,
            operation_label,
            step_up_tenant_name: conf.step_up_tenant_name.as_deref(),
            status: &conf.status,
            error,
            step_up,
            ended,
        })
    }
}

impl LiveState<Scope, Error> for ConfirmPage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(_) => return Err(Error::Invalid),
                LiveInput::Event(value) => {
                    match serde_json::from_value::<ConfirmEvent>(value.clone())
                        .map_err(|_| Error::Invalid)?
                    {
                        ConfirmEvent::Confirm { code } => {
                            self.error = None;
                            match self
                                .pages
                                .access
                                .submit_confirmation(request.db, request.scope, &self.id, &code)
                                .await
                            {
                                Ok(_) => {}
                                Err(OAuthError::Other(Error::StepUpRequired {
                                    reason: "not_enrolled",
                                    operation,
                                })) => {
                                    return Err(Error::StepUpRequired {
                                        reason: "not_enrolled",
                                        operation,
                                    });
                                }
                                Err(OAuthError::Other(Error::StepUpRequired {
                                    reason, ..
                                })) => {
                                    self.error = Some(match reason {
                                        "invalid_code" => "That code was not accepted. Enter the current code from your authenticator app.".to_owned(),
                                        "locked" => "Too many wrong codes. Wait a while, then try again with a fresh code.".to_owned(),
                                        "impersonating" => "You cannot confirm AI 2FA while viewing as someone else.".to_owned(),
                                        "unavailable" => "No authenticator is set up on this server.".to_owned(),
                                        _ => "Enter the current 6-digit code from your authenticator app.".to_owned(),
                                    });
                                }
                                Err(OAuthError::NotFound) => return Err(Error::NotFound),
                                Err(OAuthError::Other(error)) => return Err(error),
                                Err(_) => return Err(Error::Forbidden),
                            }
                        }
                        ConfirmEvent::Cancel => {
                            self.error = None;
                            let _ = self
                                .pages
                                .access
                                .cancel_confirmation(request.db, request.scope, &self.id)
                                .await;
                        }
                    }
                }
            }
            Ok(LiveBody {
                html: self.view(request.db, request.scope).await?,
                ..LiveBody::default()
            })
        })
    }
}
