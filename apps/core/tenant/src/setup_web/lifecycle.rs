//! Operator lifecycle controls; the existing suspend and reactivate contracts own every write.
use super::*;
use bilibi_tenancy::Suspension;

impl SetupPage {
    pub(super) async fn tenant_record(&self, db: &mut Db, scope: &Scope) -> Result<Value> {
        let result = self
            .pages
            .contracts
            .read(db, scope, GET, &json!({"tenant_id":self.tenant}))
            .await
            .map_err(crate::web::contract_error)?;
        Ok(result["result"].clone())
    }

    pub(super) async fn lifecycle(
        &self,
        db: &Db,
        scope: &Scope,
        change: Move,
        tenant: &Value,
    ) -> Result<Html> {
        let suspended = change == Move::Reactivate;
        let mut details = Html::EMPTY;
        if let (Some(at), Some(reason)) = (
            tenant["suspension"]["at"].as_str(),
            tenant["suspension"]["reason"].as_str(),
        ) {
            let client = db.get().await?;
            let locale = self
                .pages
                .locales
                .resolve(&**client, scope, None)
                .await?
                .locale;
            let display = self
                .pages
                .display
                .display(&**client, scope, scope.current_company(), locale)
                .await?;
            details = crate::web::suspension_text(
                &display,
                Some(&Suspension {
                    at: at.into(),
                    reason: reason.into(),
                }),
                "tenant-setup-suspended-at",
            )?;
        }
        let action = if crate::web::display_operator(db, scope, change.capability()).await? {
            render(Button {
                id: "tenant-setup-move",
                event: if suspended {
                    "request_reactivate"
                } else {
                    "request_suspend"
                },
                variant: if suspended {
                    ButtonVariant::Secondary
                } else {
                    ButtonVariant::Danger
                },
                body: Html::text(if suspended {
                    "Reactivate tenant"
                } else {
                    "Suspend tenant"
                }),
                ..Button::default()
            })?
        } else {
            Html::EMPTY
        };
        if action.is_empty() && !suspended {
            return Ok(Html::EMPTY);
        }
        Self::section(
            "tenant-setup-status",
            "Tenant status",
            None,
            if suspended {
                "Suspended since"
            } else {
                "Active"
            },
            action,
            details,
        )
    }

    pub(super) async fn move_event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
        event: &str,
    ) -> Result<()> {
        match event {
            "request_suspend" | "request_reactivate" => {
                let change = if event == "request_suspend" {
                    Move::Suspend
                } else {
                    Move::Reactivate
                };
                if !self.may(db, scope, change.capability()).await? {
                    self.flash(
                        StatusKind::Error,
                        "You do not have permission to change this tenant's status.",
                    );
                    return Ok(());
                }
                let tenant = self.tenant_record(db, scope).await?;
                let current = tenant["status"].as_str().and_then(TenantStatus::parse);
                if current.and_then(|status| status.after(change)).is_none()
                    || tenant["is_platform_operator"] == true
                {
                    self.flash(
                        StatusKind::Error,
                        "This tenant's status changed. Review it and try again.",
                    );
                    return Ok(());
                }
                self.moving = Some(MoveDraft {
                    id: self.tenant,
                    name: tenant["name"].as_str().ok_or(Error::Internal)?.into(),
                    reason: String::new(),
                    error: None,
                    change,
                });
            }
            "move_reason" => {
                if let Some(draft) = &mut self.moving {
                    draft.reason = value["reason"]
                        .as_str()
                        .unwrap_or_default()
                        .chars()
                        .take(bilibi_tenancy::REASON_MAX + 1)
                        .collect();
                    draft.error = None;
                }
            }
            "cancel_move" => self.moving = None,
            _ => {
                let Some(draft) = &mut self.moving else {
                    return Ok(());
                };
                if draft.event() != event {
                    return Err(Error::Invalid);
                }
                let Some(reason) = draft.ready() else {
                    return Ok(());
                };
                let call = Call {
                    scope,
                    credential,
                    service: SETUP_PAGES,
                    event: draft.event(),
                    contract: draft.contract(),
                };
                let input = json!({"tenant_id":self.tenant,"reason":reason});
                match self.pages.contracts.submit(db, &call, input).await {
                    Ok(_) => {
                        let message = if draft.change == Move::Suspend {
                            "This tenant is suspended."
                        } else {
                            "This tenant is active again."
                        };
                        self.moving = None;
                        self.flash(StatusKind::Success, message);
                    }
                    Err(ContractError::InvalidInput(mut fields)) => {
                        if let Some(reason) = fields
                            .remove("reason")
                            .and_then(|errors| errors.into_iter().next())
                        {
                            draft.error = Some(bilibi_ui::error_sentence("Reason", &reason));
                        } else {
                            self.moving = None;
                            self.flash(
                                StatusKind::Error,
                                "This tenant's status changed. Review it and try again.",
                            );
                        }
                    }
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        self.moving = None;
                        self.flash(
                            StatusKind::Error,
                            "You do not have permission to change this tenant's status.",
                        );
                    }
                    Err(error) => return Err(crate::web::contract_error(error)),
                }
            }
        }
        Ok(())
    }
}
