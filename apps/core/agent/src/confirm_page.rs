//! `/ai/confirm/{confirm}`: focused standalone browser page where the signed-in
//! account holder confirms an AI request: raising a connection permission, or
//! satisfying a Base Step-up check the AI hit. A Step-up check takes one 2FA
//! code; a permission raise takes one only where the tenant turned Step-up on
//! for it (ADR 43).
//!
//! No credential enters the URL. Only the owning signed-in person, while the
//! connection stays switched on, may confirm; the AI is woken via
//! `core.agent.confirm.status` as soon as they confirm or cancel.
use crate::{
    confirmations::{valid_confirm_id, Confirmation},
    web::{html, Pages},
    OAuthError, STEP_UP_PERMISSION,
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

pub(crate) const CONFIRM_TITLE: &str = "Confirm AI action";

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
    is_permission: bool,
    is_targeted: bool,
    permission_label: &'a str,
    permission_consequence: &'static str,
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
            Err(OAuthError::TenantOff) => return self.render_tenant_off(),
            Err(OAuthError::NotFound) => return Err(Error::NotFound),
            Err(OAuthError::AccessDenied) => return Err(Error::Forbidden),
            Err(OAuthError::Other(error)) => return Err(error),
            Err(_) => return Err(Error::Forbidden),
        };
        self.render(db, scope, &conf).await
    }

    fn render_tenant_off(&self) -> Result<String> {
        let connections = Html::render(&Button {
            id: "ai-confirm-connections",
            href: "/settings/ai-connections",
            body: Html::text("AI Connect"),
            ..Button::default()
        })
        .map_err(|_| Error::Internal)?;
        let ended = Html::render(
            &EmptyState::missing("AI Connect is off", bilibi_agent_api::TENANT_OFF_MESSAGE)
                .id("ai-confirm-ended"),
        )
        .map_err(|_| Error::Internal)?;
        html(ConfirmView {
            title: "AI Connect is off",
            subtitle: "AI Connect is turned off in this tenant.".to_owned(),
            connections,
            app_name: "",
            is_permission: false,
            is_targeted: false,
            permission_label: "",
            permission_consequence: "",
            operation_label: String::new(),
            step_up_tenant_name: None,
            status: "cancelled",
            error: Html::EMPTY,
            step_up: None,
            ended,
        })
    }

    async fn render(&self, db: &Db, scope: &Scope, conf: &Confirmation) -> Result<String> {
        let is_permission = conf.kind == "permission";
        let permission_label = conf
            .requested_permission
            .map_or("", bilibi_tenancy::AgentPermission::label);
        let permission_consequence = conf
            .requested_permission
            .map_or("", crate::save_without_asking_ui::consequence);
        let operation_label = self
            .pages
            .step_up
            .operation_label(&conf.operation)
            .unwrap_or(&conf.operation)
            .to_owned();
        let operation_label = match (
            self.pages.step_up.confirmation_target(&conf.operation),
            conf.target_id,
        ) {
            (Some((_, label)), Some(id)) => format!("{operation_label}. {label} {id}"),
            _ => operation_label,
        };
        let connections = Html::render(&Button {
            id: "ai-confirm-connections",
            href: "/settings/ai-connections",
            body: Html::text("AI Connect"),
            ..Button::default()
        })
        .map_err(|_| Error::Internal)?;
        let (title, subtitle) = if !conf.pending() {
            (
                if is_permission {
                    "Permission request"
                } else {
                    "2FA request from AI"
                },
                format!("Requested by {}.", conf.app_name),
            )
        } else if is_permission {
            (
                "Raise AI Connect permission?",
                format!("Let {} use {permission_label}.", conf.app_name),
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
                class: "mb-2",
                body: Html::text(message),
            })
            .map_err(|_| Error::Internal)?,
            None => Html::EMPTY,
        };
        let (step_up, ended) = if conf.pending() {
            let holder = self
                .pages
                .access
                .confirmation_scope(db, scope, conf)
                .await?;
            // A raise needs no code unless the tenant turned Step-up on for it.
            let code_step = match &holder {
                Some(holder) if is_permission => {
                    self.pages
                        .step_up
                        .required(holder, STEP_UP_PERMISSION)
                        .await?
                }
                _ => true,
            };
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
                working: if code_step {
                    "Checking…"
                } else {
                    "Saving…"
                },
                body: Html::text(match (is_permission, code_step) {
                    (true, true) => "Raise permission with 2FA",
                    (true, false) => "Raise permission",
                    (false, _) => "Confirm with 2FA",
                }),
                ..Button::default()
            })
            .map_err(|_| Error::Internal)?;
            let mut step = if code_step {
                let methods: Vec<ProofMethod> = match &holder {
                    Some(holder) => self.pages.step_up.enrolled_methods(holder).await?,
                    None => Vec::new(),
                }
                .into_iter()
                .map(|m| ProofMethod::new(m.id, m.label, m.code_length, m.numeric))
                .collect();
                let code =
                    Html::render(&ProofInput::new("ai-confirm-code", "code", methods.clone()))
                        .map_err(|_| Error::Internal)?;
                let return_to = format!("/ai/confirm/{}", conf.id);
                let enrolled = !methods.is_empty();
                let impersonating = scope.impersonator().is_some();
                let setup_href = if enrolled || impersonating {
                    String::new()
                } else {
                    self.pages.access.step_up_prompt(scope, &return_to).await
                };
                let mut step = StepUp::new(enrolled, setup_href).impersonating(impersonating);
                step.code = code;
                step
            } else {
                // No code to take: the shared footer with the two actions only.
                StepUp::new(true, String::new())
            };
            step.actions = confirm;
            step.secondary_actions = cancel;
            (Some(step), Html::EMPTY)
        } else {
            let (heading, detail) = match conf.status.as_str() {
                "confirmed" if is_permission => (
                    "Permission raised",
                    format!(
                        "{} now uses {permission_label}. Return to {} to continue.", conf.app_name, conf.app_name
                    ),
                ),
                "confirmed" if conf.target_id.is_some() => (
                    "2FA confirmed",
                    format!(
                        "This action is confirmed once for {}. Return to {} to continue.",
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
                    "This confirmation link expired before it was used. Nothing changed. Ask your AI bot for a new link if you still want to proceed.".to_owned(),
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
            is_permission,
            is_targeted: conf.target_id.is_some(),
            permission_label,
            permission_consequence,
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
                                Err(OAuthError::TenantOff) => {}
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

impl crate::AgentAccess {
    /// The scope a confirmation is checked against: the account and tenant its
    /// policy and code belong to. `None` when this person cannot act there.
    async fn confirmation_scope(
        &self,
        db: &Db,
        scope: &Scope,
        conf: &Confirmation,
    ) -> bilibi_database::Result<Option<Scope>> {
        if (conf.step_up_tenant, conf.step_up_user) == (scope.tenant(), scope.user()) {
            return Ok(Some(scope.clone()));
        }
        let client = db.get().await?;
        match self
            .users
            .acting_scope(&**client, scope, conf.step_up_tenant, conf.step_up_user)
            .await
        {
            Ok(target) => Ok(Some(target)),
            Err(Error::Unauthorized | Error::Forbidden | Error::NotFound | Error::Invalid) => {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}
