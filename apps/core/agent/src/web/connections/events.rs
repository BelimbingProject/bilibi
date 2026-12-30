//! The events of the connections page.
use super::*;

impl LiveState<Scope, Error> for ConnectionsPage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut redirect = None;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(_) => {}
                LiveInput::Event(value) => {
                    match serde_json::from_value::<ConnectionsEvent>(value.clone())
                        .map_err(|_| Error::Invalid)?
                    {
                        ConnectionsEvent::SaveRequest { job, connection } => {
                            self.flash = Some(
                                match crate::standing::ui::save(
                                    &self.pages,
                                    request.db,
                                    request.scope,
                                    request.credential,
                                    &job,
                                    &connection,
                                )
                                .await
                                {
                                    Ok(()) => {
                                        redirect = Some("/ai/chat#saved-requests".to_owned());
                                        Flash::new(StatusKind::Success, "Request saved.")
                                    }
                                    Err(Error::Invalid | Error::Forbidden | Error::NotFound) => {
                                        Flash::new(
                                            StatusKind::Error,
                                            "Choose an AI app working in this tenant. A company sign-in app needs its own company.",
                                        )
                                    }
                                    Err(error) => return Err(error),
                                },
                            );
                        }
                        ConnectionsEvent::Grid { fields } => {
                            let value = serde_json::to_value(fields).map_err(|_| Error::Invalid)?;
                            let values = params::string_values_checked(&value, params::FIELD_LIMIT)
                                .map_err(Error::refused)?;
                            self.columns
                                .handle(request.db, request.scope, &values)
                                .await;
                        }
                        ConnectionsEvent::RoleCapsGrid { fields } => {
                            let value = serde_json::to_value(fields).map_err(|_| Error::Invalid)?;
                            let values = params::string_values_checked(&value, params::FIELD_LIMIT)
                                .map_err(Error::refused)?;
                            self.role_cap_columns
                                .handle(request.db, request.scope, &values)
                                .await;
                        }
                        ConnectionsEvent::Revoke { id } => {
                            self.pending = Some(parse_connection_id(&id)?);
                        }
                        ConnectionsEvent::CancelRevoke => self.pending = None,
                        ConnectionsEvent::ConfirmRevoke => {
                            self.confirm(request.db, request.scope, request.credential)
                                .await?
                        }
                        ConnectionsEvent::SwitchOn { id } => {
                            self.switch_on(request.db, request.scope, &id).await?;
                        }
                        ConnectionsEvent::SwitchOff { id } => {
                            let id = parse_connection_id(&id)?;
                            crate::connections_ops::switch_off_from_page(
                                request.db,
                                request.scope,
                                request.credential,
                                id,
                            )
                            .await?;
                        }
                        ConnectionsEvent::Permission { id } => {
                            let id = parse_connection_id(&id)?;
                            let app = self
                                .pages
                                .access
                                .list_connections(request.db, request.scope)
                                .await
                                .map_err(oauth_error)?
                                .into_iter()
                                .find(|row| row.id == id && row.revoked_at.is_none())
                                .ok_or(Error::NotFound)?;
                            self.pending_permission =
                                Some(crate::save_without_asking_ui::PendingPermission::open(app));
                        }
                        ConnectionsEvent::CancelPermission => self.pending_permission = None,
                        ConnectionsEvent::ChatPush { id } => {
                            let id = parse_connection_id(&id)?;
                            let app = self
                                .pages
                                .access
                                .list_connections(request.db, request.scope)
                                .await
                                .map_err(oauth_error)?
                                .into_iter()
                                .find(|row| row.id == id && row.revoked_at.is_none())
                                .ok_or(Error::NotFound)?;
                            self.pending_chat_push =
                                Some(crate::chat_push_ui::PendingChatPush::open(app));
                        }
                        ConnectionsEvent::CancelChatPush => self.pending_chat_push = None,
                        ConnectionsEvent::SaveChatPush {
                            push_url,
                            app_url,
                            rotate_secret,
                        } => {
                            if let Some(mut pending) = self.pending_chat_push.take() {
                                let rotate = match rotate_secret.as_ref() {
                                    Some(Value::Bool(b)) => *b,
                                    Some(Value::String(s)) => {
                                        matches!(s.as_str(), "1" | "true" | "on" | "yes")
                                    }
                                    _ => false,
                                };
                                match crate::chat_push_ui::save(
                                    request.db,
                                    request.scope,
                                    request.credential,
                                    &mut pending,
                                    &push_url,
                                    &app_url,
                                    rotate,
                                )
                                .await?
                                {
                                    crate::chat_push_ui::SavePushOutcome::Saved => {
                                        self.flash = Some(Flash::new(
                                            StatusKind::Success,
                                            "AI Chat delivery saved.",
                                        ));
                                    }
                                    crate::chat_push_ui::SavePushOutcome::ShowSecret
                                    | crate::chat_push_ui::SavePushOutcome::Retry => {
                                        self.pending_chat_push = Some(pending);
                                    }
                                    crate::chat_push_ui::SavePushOutcome::Gone => {
                                        self.flash = Some(Flash::new(
                                            StatusKind::Error,
                                            "That connection is no longer active.",
                                        ));
                                    }
                                }
                            }
                        }
                        ConnectionsEvent::ConfirmPermission { level } => {
                            if let Some(mut pending) = self.pending_permission.take() {
                                match crate::save_without_asking_ui::confirm(
                                    &self.pages,
                                    request.db,
                                    request.scope,
                                    &mut pending,
                                    &level,
                                )
                                .await?
                                {
                                    crate::save_without_asking_ui::ConfirmOutcome::Applied => {
                                        self.flash = Some(Flash::new(
                                            StatusKind::Success,
                                            "Permission changed.",
                                        ));
                                    }
                                    crate::save_without_asking_ui::ConfirmOutcome::Confirm(url) => {
                                        redirect = Some(url)
                                    }
                                    crate::save_without_asking_ui::ConfirmOutcome::Retry => {
                                        self.pending_permission = Some(pending);
                                    }
                                    crate::save_without_asking_ui::ConfirmOutcome::Gone => {
                                        self.flash = Some(Flash::new(
                                            StatusKind::Error,
                                            "That connection is no longer active.",
                                        ));
                                    }
                                }
                            }
                        }
                        ConnectionsEvent::RenameConnectionLabel {
                            id,
                            field,
                            original,
                            value,
                        } => {
                            if field != "label" {
                                return Err(Error::Invalid);
                            }
                            let id = parse_connection_id(&id)?;
                            let label = value.trim();
                            let status = if !crate::valid_label(label) {
                                CommitStatus::refusal(
                                    "app name",
                                    label,
                                    &["must use 1 to 64 printable characters"],
                                )
                            } else {
                                match self
                                    .pages
                                    .access
                                    .rename_connection(
                                        request.db,
                                        request.scope,
                                        id,
                                        &original,
                                        label,
                                    )
                                    .await
                                {
                                    Ok(None) => CommitStatus::Saved,
                                    Ok(Some(current)) => CommitStatus::Conflict {
                                        label: "App name".into(),
                                        value: Html::text(&current),
                                    },
                                    Err(OAuthError::NotFound | OAuthError::InvalidGrant) => {
                                        self.flash = Some(Flash::new(
                                            StatusKind::Error,
                                            "This connection is no longer available to rename.",
                                        ));
                                        CommitStatus::failure()
                                    }
                                    Err(_) => CommitStatus::failure(),
                                }
                            };
                            self.rename_statuses
                                .put(format!("connection-label-{id}"), status);
                        }
                        ConnectionsEvent::RenameConnectionHandle {
                            id,
                            field,
                            original,
                            value,
                        } => {
                            if field != "handle" {
                                return Err(Error::Invalid);
                            }
                            let id = parse_connection_id(&id)?;
                            let normalized = crate::chat::normalize_handle(&value);
                            let status = match self
                                .pages
                                .access
                                .rename_handle(
                                    request.db,
                                    request.scope,
                                    id,
                                    Some(&original),
                                    &normalized,
                                )
                                .await
                            {
                                Ok(None) => CommitStatus::Saved,
                                Ok(Some(current)) => CommitStatus::Conflict {
                                    label: "Handle".into(),
                                    value: Html::text(&current),
                                },
                                Err(OAuthError::InvalidRequest) => CommitStatus::refusal(
                                    "handle",
                                    &normalized,
                                    &["use 1 to 63 lowercase letters, digits, hyphens or underscores, starting with a letter or digit"],
                                ),
                                Err(OAuthError::HandleTaken) => CommitStatus::refusal(
                                    "handle",
                                    &normalized,
                                    &["is already used by another live connection"],
                                ),
                                Err(OAuthError::NotFound | OAuthError::InvalidGrant) => {
                                    self.flash = Some(Flash::new(
                                        StatusKind::Error,
                                        "This connection is no longer available to rename.",
                                    ));
                                    CommitStatus::failure()
                                }
                                Err(_) => CommitStatus::failure(),
                            };
                            self.rename_statuses
                                .put(format!("connection-handle-{id}"), status);
                        }
                        ConnectionsEvent::RoleCap { role_code } => {
                            let client = request.db.get().await?;
                            if crate::self_service(request.scope).is_ok()
                                && bilibi_authz::holds_proof(
                                    &**client,
                                    request.scope,
                                    crate::MANAGE_PERMISSION_CAPS,
                                )
                                .await
                                .unwrap_or(false)
                            {
                                let entry = crate::role_caps::list_role_caps(
                                    &**client,
                                    &self.pages.settings,
                                    request.scope,
                                )
                                .await?
                                .into_iter()
                                .find(|role| role.code == role_code);
                                match entry {
                                    Some(role) => {
                                        self.pending_role_cap =
                                            Some(crate::role_caps_ui::PendingRoleCap::open(&role));
                                    }
                                    None => {
                                        self.flash =
                                            Some(Flash::new(StatusKind::Error, "Role not found."));
                                    }
                                }
                            } else {
                                self.flash = Some(Flash::new(
                                    StatusKind::Error,
                                    bilibi_ui::forbidden("change AI Connect role caps"),
                                ));
                            }
                        }
                        ConnectionsEvent::CancelRoleCap => self.pending_role_cap = None,
                        ConnectionsEvent::ConfirmRoleCap { level } => {
                            if let Some(mut pending) = self.pending_role_cap.take() {
                                match crate::role_caps_ui::confirm(
                                    request.db,
                                    request.scope,
                                    request.credential,
                                    &mut pending,
                                    &level,
                                )
                                .await?
                                {
                                    crate::role_caps_ui::SaveRoleCapOutcome::Saved => {
                                        self.flash = Some(Flash::new(
                                            StatusKind::Success,
                                            "Role cap saved.",
                                        ));
                                    }
                                    crate::role_caps_ui::SaveRoleCapOutcome::Retry => {
                                        self.pending_role_cap = Some(pending);
                                    }
                                    crate::role_caps_ui::SaveRoleCapOutcome::Forbidden => {
                                        self.flash = Some(Flash::new(
                                            StatusKind::Error,
                                            bilibi_ui::forbidden("change AI Connect role caps"),
                                        ));
                                    }
                                }
                            }
                        }
                        ConnectionsEvent::TenantAiOff => {
                            let client = request.db.get().await?;
                            if crate::self_service(request.scope).is_ok()
                                && bilibi_authz::holds_proof(
                                    &**client,
                                    request.scope,
                                    crate::MANAGE_TENANT_SWITCH,
                                )
                                .await
                                .unwrap_or(false)
                            {
                                self.pending_tenant_ai_off = true;
                            } else {
                                self.flash = Some(Flash::new(
                                    StatusKind::Error,
                                    bilibi_ui::forbidden("change AI Connect for this tenant"),
                                ));
                            }
                        }
                        ConnectionsEvent::CancelTenantAiOff => {
                            self.pending_tenant_ai_off = false;
                        }
                        ConnectionsEvent::ConfirmTenantAiOff => {
                            self.pending_tenant_ai_off = false;
                            match crate::tenant_switch::switch_off_from_page(
                                request.db,
                                request.scope,
                                request.credential,
                            )
                            .await
                            {
                                Ok(()) => {
                                    self.flash = Some(Flash::new(
                                        StatusKind::Success,
                                        "AI Connect turned off in this tenant.",
                                    ));
                                }
                                Err(
                                    bilibi_agent_api::Error::Forbidden
                                    | bilibi_agent_api::Error::ChannelNotAllowed,
                                ) => {
                                    self.flash = Some(Flash::new(
                                        StatusKind::Error,
                                        bilibi_ui::forbidden("change AI Connect for this tenant"),
                                    ));
                                }
                                Err(bilibi_agent_api::Error::Backend(error)) => return Err(error),
                                Err(_) => {
                                    self.flash = Some(Flash::new(
                                        StatusKind::Error,
                                        "AI Connect could not be turned off.",
                                    ));
                                }
                            }
                        }
                        ConnectionsEvent::TenantAiOn => {
                            self.pending_tenant_ai_off = false;
                            match self
                                .pages
                                .access
                                .enable_tenant_ai(request.db, request.scope)
                                .await
                            {
                                Ok(_) => {
                                    self.flash = Some(Flash::new(
                                        StatusKind::Success,
                                        "AI Connect turned on in this tenant.",
                                    ));
                                }
                                Err(OAuthError::AccessDenied) => {
                                    self.flash = Some(Flash::new(
                                        StatusKind::Error,
                                        bilibi_ui::forbidden("change AI Connect for this tenant"),
                                    ));
                                }
                                Err(OAuthError::Other(error)) => return Err(error),
                                Err(_) => {
                                    self.flash = Some(Flash::new(
                                        StatusKind::Error,
                                        "AI Connect could not be turned on.",
                                    ));
                                }
                            }
                        }
                        ConnectionsEvent::ShowEarlier => self.show_earlier = true,
                        ConnectionsEvent::HideEarlier => self.show_earlier = false,
                        ConnectionsEvent::ClearFlash { key } => clear_flash(&mut self.flash, &key),
                    }
                }
            }
            Ok(LiveBody {
                html: self.view(request.db, request.scope).await?,
                redirect,
                ..LiveBody::default()
            })
        })
    }
    fn subscriptions(&mut self) -> Vec<bilibi_ui::page::Subscription> {
        let mut subscriptions = vec![self.pages.access.subscribe_connections()];
        if let Some(viewer) = &self.viewer {
            subscriptions.push(self.pages.access.subscribe_liveness(viewer));
        }
        subscriptions
    }
}
