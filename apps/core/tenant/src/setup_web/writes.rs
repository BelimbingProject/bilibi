//! The writes of a tenant's setup page: invitations, a company's own
//! fields and tenant settings, each under the tenant-setup scope.
use super::*;

impl SetupPage {
    pub(super) async fn invite(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        if !self.may(db, scope, bilibi_tenancy::SETUP).await? {
            self.inviting = None;
            self.flash(
                StatusKind::Error,
                bilibi_ui::forbidden_server_owner(MEMBERS_DENIED),
            );
            return Ok(());
        }
        let posted = params::form_values_checked(value, "invitation", params::FIELD_LIMIT)
            .map_err(Error::refused)?;
        let mut roles: Vec<i64> = value
            .get("invitation[roles][]")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter_map(|role| role.parse().ok())
            .filter(|role| *role > 0)
            .collect();
        roles.sort_unstable();
        roles.dedup();
        let draft = InviteDraft {
            name: posted.get("name").cloned().unwrap_or_default(),
            email: posted.get("email").cloned().unwrap_or_default(),
            roles,
            ..InviteDraft::default()
        };
        let setup = self.setup(db, scope).await?;
        let call = Call {
            scope: &setup,
            credential,
            service: SETUP_PAGES,
            event: INVITE,
            contract: INVITATION_CREATE,
        };
        let input = json!({"name": draft.name, "email": draft.email, "role_ids": draft.roles});
        match self.pages.contracts.submit(db, &call, input).await {
            Ok(_) => {
                self.inviting = None;
                self.flash(
                    StatusKind::Success,
                    format!(
                        "Invitation created for {}. The Members list shows when its email is sent.",
                        draft.email.trim()
                    ),
                );
            }
            Err(ContractError::InvalidInput(errors)) => {
                let mut draft = draft;
                for (field, messages) in errors {
                    let field = if field.starts_with("role_ids") {
                        "roles".to_owned()
                    } else {
                        field
                    };
                    draft.errors.entry(field).or_default().extend(messages);
                }
                self.inviting = Some(draft);
            }
            Err(ContractError::Backend(
                error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
            )) => return Err(error),
            Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                self.inviting = Some(InviteDraft {
                    error: bilibi_ui::forbidden_server_owner(MEMBERS_DENIED),
                    ..draft
                });
            }
            Err(ContractError::Backend(Error::Refused(reason))) => {
                self.inviting = Some(InviteDraft {
                    error: reason,
                    ..draft
                });
            }
            Err(_) => {
                self.inviting = Some(InviteDraft {
                    error: "The invitation was not sent. Try again.".into(),
                    ..draft
                });
            }
        }
        Ok(())
    }

    pub(super) async fn save_company(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        let field = get("field").ok_or(Error::Invalid)?;
        let (_, label) = COMPANY_FIELDS
            .iter()
            .find(|(key, _)| *key == field)
            .ok_or(Error::Invalid)?;
        let id = params::positive_id(get("id")).ok_or(Error::Invalid)?;
        let submitted = get("value").ok_or(Error::Invalid)?;
        let key = format!("company-{id}-{field}");
        if !self.may(db, scope, bilibi_tenancy::SETUP).await? {
            self.statuses.put(
                key,
                CommitStatus::Error(bilibi_ui::forbidden_server_owner(COMPANIES_DENIED)),
            );
            return Ok(());
        }
        let setup = self.setup(db, scope).await?;
        let version = {
            let client = db.get().await?;
            match bilibi_company::detail(&**client, &setup, id).await {
                Ok((company, _)) => company.version,
                Err(Error::NotFound) => {
                    self.statuses.put(
                        key,
                        CommitStatus::Error("This company no longer exists.".into()),
                    );
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
        };
        let posted = get("version").and_then(|version| version.parse::<i64>().ok());
        if posted.is_some_and(|posted| posted != version) {
            self.statuses
                .put(key, CommitStatus::Error(bilibi_ui::stale_record().into()));
            return Ok(());
        }
        // An empty optional fact clears it; the name is required.
        let fact = match submitted.trim() {
            "" if field != "name" => Value::Null,
            text => json!(text),
        };
        let call = Call {
            scope: &setup,
            credential,
            service: SETUP_PAGES,
            event: "save_company",
            contract: COMPANY_UPDATE,
        };
        let status = match self
            .pages
            .contracts
            .submit(
                db,
                &call,
                json!({"company_id":id,"version":version,"fields":{field:fact}}),
            )
            .await
        {
            Ok(_) => CommitStatus::Saved,
            Err(ContractError::InvalidInput(fields)) => {
                let messages: Vec<&str> = fields.values().flatten().map(String::as_str).collect();
                CommitStatus::refusal(label, submitted, &messages)
            }
            Err(ContractError::Backend(Error::Conflict | Error::Stale { .. })) => {
                CommitStatus::Error(bilibi_ui::stale_record().into())
            }
            Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                CommitStatus::Error(bilibi_ui::forbidden_server_owner(COMPANIES_DENIED))
            }
            Err(ContractError::Backend(
                error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
            )) => return Err(error),
            Err(ContractError::Backend(Error::Refused(reason))) => CommitStatus::Error(reason),
            Err(_) => CommitStatus::failure(),
        };
        self.statuses.put(key, status);
        Ok(())
    }

    pub(super) async fn save_setting(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        let key = get("id")
            .filter(|key| key.len() <= 255)
            .ok_or(Error::Invalid)?;
        let dom = format!("setting-{}", key.replace(['.', '_'], "-"));
        if !self.may(db, scope, bilibi_tenancy::SETUP).await? {
            self.statuses.put(
                dom,
                CommitStatus::Error(bilibi_ui::forbidden_server_owner(SETTINGS_DENIED)),
            );
            return Ok(());
        }
        let setup = self.setup(db, scope).await?;
        let event = match get("type") {
            Some("turn_on_setting") => "turn_on_setting",
            Some("turn_off_setting") => "turn_off_setting",
            _ => "save_setting",
        };
        let submitted = match event {
            "turn_on_setting" | "turn_off_setting" => {
                let listed = self
                    .pages
                    .contracts
                    .read(db, &setup, SETTINGS_LIST, &json!({}))
                    .await
                    .map_err(crate::web::contract_error)?;
                listed["result"]["settings"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|setting| {
                        setting["key"].as_str() == Some(key) && setting["set_supported"] == true
                    })
                    .and_then(|setting| setting["value"].as_bool())
                    .ok_or(Error::Invalid)?;
                if event == "turn_on_setting" {
                    "true"
                } else {
                    "false"
                }
            }
            _ => get("value").ok_or(Error::Invalid)?,
        };
        let call = Call {
            scope: &setup,
            credential,
            service: SETUP_PAGES,
            event,
            contract: SETTING_SET,
        };
        let status = match self
            .pages
            .contracts
            .submit(db, &call, json!({"key":key,"value":submitted}))
            .await
        {
            Ok(_) => CommitStatus::Saved,
            Err(ContractError::InvalidInput(fields)) => {
                let messages: Vec<&str> = fields.values().flatten().map(String::as_str).collect();
                CommitStatus::refusal("Value", submitted, &messages)
            }
            Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                CommitStatus::Error(bilibi_ui::forbidden_server_owner(SETTINGS_DENIED))
            }
            Err(ContractError::Backend(
                error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
            )) => return Err(error),
            Err(ContractError::Backend(Error::Refused(reason))) => CommitStatus::Error(reason),
            Err(_) => CommitStatus::failure(),
        };
        self.statuses.put(dom, status);
        Ok(())
    }
    pub(super) async fn restore_setting(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        key: &str,
        event: &str,
    ) -> Result<()> {
        if !self.may(db, scope, bilibi_tenancy::SETUP).await? {
            self.flash(
                StatusKind::Error,
                bilibi_ui::forbidden_server_owner(SETTINGS_DENIED),
            );
            return Ok(());
        }
        let setup = self.setup(db, scope).await?;
        let call = Call {
            scope: &setup,
            credential,
            service: SETUP_PAGES,
            event,
            contract: SETTING_RESTORE,
        };
        match self
            .pages
            .contracts
            .submit(db, &call, json!({"key":key}))
            .await
        {
            Ok(_) => self.flash(
                StatusKind::Success,
                "The setting uses the inherited value again.",
            ),
            Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => self.flash(
                StatusKind::Error,
                bilibi_ui::forbidden_server_owner(SETTINGS_DENIED),
            ),
            Err(ContractError::Backend(
                error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
            )) => return Err(error),
            Err(_) => self.flash(StatusKind::Error, "The setting was not restored."),
        }
        Ok(())
    }
}
