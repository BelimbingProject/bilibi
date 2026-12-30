//! The page's events and the writes behind them.
use super::*;

impl Detail {
    pub(super) async fn submit(
        &self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        contract: &'static str,
        input: Value,
    ) -> Result<std::result::Result<Value, Refusal>> {
        let call = self.pages.call(scope, credential, event, contract);
        let (forbidden, failed) = if contract == "core.activity.close" {
            (DONE_FORBIDDEN, DONE_FAILED)
        } else {
            (FORBIDDEN, "The change was not saved. Try again.")
        };
        match self.pages.contracts.submit(db, &call, input).await {
            Ok(value) => Ok(Ok(value)),
            Err(error) => Ok(Err(refusal(error, forbidden, failed)?)),
        }
    }

    /// One field's save: the patch for that field alone.
    async fn save_field(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let field = value["field"].as_str().ok_or(Error::Invalid)?;
        if !FIELDS.iter().any(|(key, _)| *key == field)
            || value["id"].as_str() != Some(&self.id.to_string())
        {
            return Err(Error::Invalid);
        }
        let submitted = value["value"].as_str().ok_or(Error::Invalid)?;
        let version = value["version"]
            .as_str()
            .and_then(|v| v.parse::<i64>().ok())
            .ok_or(Error::Invalid)?;
        let mut patch = json!({});
        match field {
            "starts_at" | "ends_at" | "due_at" | "start_at" => match Clock::parse_in_zone(
                value["timezone"].as_str().unwrap_or_default(),
                submitted,
            ) {
                Ok(time) => patch[field] = json!(time.map(|t| t.to_string()).unwrap_or_default()),
                Err(()) => {
                    self.statuses.put(
                        field,
                        CommitStatus::refusal(label(field), submitted, &["is not a date and time"]),
                    );
                    return Ok(());
                }
            },
            "shared" => patch["shared"] = json!(submitted == "shared"),
            "reminders" => match reminder_choices::parse(submitted) {
                Some(Some(minutes)) => patch["reminder_minutes"] = json!(minutes),
                Some(None) => patch["reminder_minutes_default"] = json!(true),
                None => return Err(Error::Invalid),
            },
            "reminder_email" => match reminder_choices::parse_email(submitted) {
                Some(email) => patch["reminder_email"] = json!(email),
                None => return Err(Error::Invalid),
            },
            "assignee" => {
                let user = if submitted == "me" {
                    scope.user()
                } else {
                    submitted.parse::<i64>().map_err(|_| Error::Invalid)?
                };
                patch["assignee_user_id"] = json!(user);
            }
            _ => patch[field] = json!(submitted),
        }
        let status = match self
            .submit(
                db,
                scope,
                credential,
                "save_field",
                "core.activity.update",
                json!({"id": self.id, "version": version, "patch": patch}),
            )
            .await?
        {
            Ok(_) => CommitStatus::Saved,
            Err(Refusal::Fields(fields)) if fields.keys().all(|path| field_of(path) == field) => {
                let reasons: Vec<&str> = fields.values().flatten().map(String::as_str).collect();
                CommitStatus::refusal(label(field), submitted, &reasons)
            }
            // A rule on another field (Held on a call that has not ended)
            // names that field.
            Err(Refusal::Fields(fields)) => CommitStatus::Error(sentences(&fields)),
            Err(Refusal::Message(message)) => CommitStatus::Error(message),
        };
        self.statuses.put(field, status);
        Ok(())
    }

    /// Points the activity at another record (`pick_related`), or at none
    /// (`clear_related`).
    async fn save_related(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        related: Option<Reference>,
    ) -> Result<()> {
        let activity = self.pages.activities.get(db, scope, self.id).await?;
        let related = related.map_or(
            json!({"kind": "", "id": ""}),
            |r| json!({"kind": r.kind, "id": r.id}),
        );
        let status = match self
            .submit(
                db,
                scope,
                credential,
                event,
                "core.activity.update",
                json!({"id": self.id, "version": activity.version, "patch": {"related": related}}),
            )
            .await?
        {
            Ok(_) => {
                self.query.clear();
                self.hits.clear();
                CommitStatus::Saved
            }
            Err(Refusal::Fields(fields)) => CommitStatus::Error(
                fields
                    .values()
                    .flatten()
                    .map(|m| bilibi_ui::error_sentence("Related to", m))
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            Err(Refusal::Message(message)) => CommitStatus::Error(message),
        };
        self.statuses.put("related", status);
        Ok(())
    }

    pub(super) async fn handle(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<Option<LiveBody>> {
        let name = event(value)?;
        if Dialog::event(
            &mut self.dialog,
            db,
            &self.pages,
            scope,
            credential,
            name,
            value,
        )
        .await?
        {
            return Ok(None);
        }
        match name {
            "browser_timezone" => self.zone.accept(value),
            "open_assignee" => self.assignee_search = Some(String::new()),
            "search_assignee" => {
                if let Some(query) = &mut self.assignee_search {
                    let form =
                        params::form_values_checked(value, "staff", bilibi_user::STAFF_SEARCH_MAX)
                            .map_err(Error::refused)?;
                    *query = form.get("search").cloned().unwrap_or_default();
                }
            }
            "cancel_assignee" => self.assignee_search = None,
            "save_field" if value.get("record").is_some() => {
                if self.assignee_search.take().is_some() {
                    let pick = json!({"id": self.id.to_string(), "field": "assignee",
                        "version": self.assignee_version.to_string(), "value": value["record"]});
                    self.save_field(db, scope, credential, &pick).await?;
                }
            }
            // Every render checks the current diary again.
            "retry_availability" => {}
            "save_field" => self.save_field(db, scope, credential, value).await?,
            "respond" => {
                let form = params::form_values_checked(value, "answer", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let guest = form
                    .get("guest")
                    .and_then(|v| v.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                let response = form
                    .get("response")
                    .and_then(|v| Response::parse(v))
                    .ok_or(Error::Invalid)?;
                let key = format!("response-{guest}");
                let status = match self
                    .submit(
                        db,
                        scope,
                        credential,
                        "respond",
                        "core.activity.respond",
                        json!({"id": self.id, "guest_id": guest, "response": response.code()}),
                    )
                    .await?
                {
                    Ok(_) => CommitStatus::Saved,
                    Err(refusal) => CommitStatus::Error(Self::refused(refusal)),
                };
                self.statuses.put(&key, status);
            }
            "guest_change" => {
                let form = params::form_values_checked(value, "guest", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.guest_email = form
                    .get("email")
                    .cloned()
                    .unwrap_or_default()
                    .chars()
                    .take(254)
                    .collect();
                let query: String = form
                    .get("person_search")
                    .cloned()
                    .unwrap_or_default()
                    .chars()
                    .take(100)
                    .collect();
                if query != self.guest_query {
                    self.guest_query = query;
                    self.guest_hits = if self.guest_query.trim().is_empty() {
                        Vec::new()
                    } else {
                        self.pages
                            .records
                            .search(db, scope, &["person"], &self.guest_query)
                            .await?
                    };
                }
            }
            "pick_guest" => {
                let person = value["record"]
                    .as_str()
                    .and_then(|v| v.strip_prefix("person:"))
                    .and_then(|v| v.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                self.add_guest(db, scope, credential, name, json!({"person_id": person}))
                    .await?;
            }
            "clear_guest" => {
                self.guest_query.clear();
                self.guest_hits.clear();
            }
            "add_guest_email" => {
                let form = params::form_values_checked(value, "guest", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let email = form.get("email").cloned().unwrap_or_default();
                if email.trim().is_empty() {
                    self.flash = Some((
                        StatusKind::Error,
                        "Enter an email address, or find a person to add.".into(),
                    ));
                } else {
                    self.guest_email = email.clone();
                    self.add_guest(db, scope, credential, name, json!({"email": email.trim()}))
                        .await?;
                }
            }
            "request_person" => {
                let guest = value["guest"]
                    .as_str()
                    .and_then(|v| v.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                let rows = self.pages.activities.guests(db, scope, self.id).await?;
                let email = rows
                    .iter()
                    .find(|g| g.id == guest && g.user_id.is_none() && g.person.is_none())
                    .and_then(|g| g.email.clone())
                    .ok_or(Error::Invalid)?;
                self.person_dialog = Some(PersonDialog {
                    guest,
                    email,
                    name: String::new(),
                    errors: Vec::new(),
                });
            }
            "cancel_person" => self.person_dialog = None,
            "create_person" => {
                let form = params::form_values_checked(value, "person", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let Some(dialog) = &mut self.person_dialog else {
                    return Ok(None);
                };
                dialog.name = form.get("name").cloned().unwrap_or_default();
                let input = json!({"id": self.id, "guest_id": dialog.guest, "name": dialog.name});
                match self
                    .submit(
                        db,
                        scope,
                        credential,
                        name,
                        "core.activity.create_person_guest",
                        input,
                    )
                    .await?
                {
                    Ok(_) => {
                        self.person_dialog = None;
                        self.flash = Some((
                            StatusKind::Success,
                            "Person created; they are on the guest list in place of the address."
                                .into(),
                        ));
                    }
                    Err(refusal) => {
                        if let Some(dialog) = &mut self.person_dialog {
                            dialog.errors = vec![Self::refused(refusal)];
                        }
                    }
                }
            }
            "remove_guest" => {
                let guest = value["guest"]
                    .as_str()
                    .and_then(|v| v.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                match self
                    .submit(
                        db,
                        scope,
                        credential,
                        name,
                        "core.activity.remove_guest",
                        json!({"id": self.id, "guest_id": guest}),
                    )
                    .await?
                {
                    Ok(_) => self.flash = Some((StatusKind::Success, "Guest removed.".into())),
                    Err(refusal) => self.flash = Some((StatusKind::Error, Self::refused(refusal))),
                }
            }
            "request_send_invites" => {
                let (modal, flash) =
                    InviteModal::start(db, &self.pages, scope, credential, self.id).await?;
                self.invite_modal = modal;
                if let Some(flash) = flash {
                    self.flash = Some(flash);
                }
            }
            "retry_invite" => {
                let guest = value["guest"]
                    .as_str()
                    .and_then(|v| v.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                let (modal, flash) =
                    InviteModal::for_guest(db, &self.pages, scope, self.id, guest).await?;
                self.invite_modal = modal;
                if let Some(flash) = flash {
                    self.flash = Some(flash);
                }
            }
            "invites_change" => {
                if let Some(modal) = &mut self.invite_modal {
                    modal.read_form(value)?;
                }
            }
            "close_invites" => self.invite_modal = None,
            "send_invites" => {
                let Some(mut modal) = self.invite_modal.take() else {
                    return Ok(None);
                };
                match modal
                    .submit(db, &self.pages, scope, credential, self.id, value)
                    .await?
                {
                    InviteOutcome::Closed(flash) => {
                        if let Some(flash) = flash {
                            self.flash = Some(flash);
                        }
                    }
                    InviteOutcome::Open => self.invite_modal = Some(modal),
                }
            }
            "related_change" => {
                let form = params::form_values_checked(value, "related", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let query: String = form
                    .get("record_search")
                    .cloned()
                    .unwrap_or_default()
                    .chars()
                    .take(100)
                    .collect();
                if query != self.query {
                    self.query = query;
                    self.hits = if self.query.trim().is_empty() {
                        Vec::new()
                    } else {
                        self.pages
                            .records
                            .search(
                                db,
                                scope,
                                &super::related_kinds(&self.pages.records),
                                &self.query,
                            )
                            .await?
                    };
                }
            }
            "pick_related" => {
                let (kind, id) = value["record"]
                    .as_str()
                    .and_then(|v| v.split_once(':'))
                    .ok_or(Error::Invalid)?;
                self.save_related(db, scope, credential, name, Some(Reference::new(kind, id)))
                    .await?;
            }
            "clear_related" => self.save_related(db, scope, credential, name, None).await?,
            "reopen" => {
                self.flash = Some(
                    match super::reopen_activity(
                        db,
                        &self.pages,
                        scope,
                        credential,
                        &json!({"id": self.id.to_string()}),
                    )
                    .await?
                    {
                        Ok(message) => (StatusKind::Success, message),
                        Err(message) => (StatusKind::Error, message),
                    },
                );
            }
            "request_delete" => {
                let a = self.pages.activities.get(db, scope, self.id).await?;
                if a.series_id.is_some() {
                    self.delete_dialog = Some((a.version, Vec::new()));
                } else {
                    self.confirm = Some(Confirm::Delete);
                }
            }
            "cancel_delete_series" => self.delete_dialog = None,
            "delete_series" => {
                if let Some(body) = self.delete_series(db, scope, credential, value).await? {
                    return Ok(Some(body));
                }
            }
            "request_series_edit" => {
                let a = self.pages.activities.get(db, scope, self.id).await?;
                let clock = Clock::new(db, &self.pages, scope, self.zone.zone.as_deref()).await?;
                if a.series_id.is_some() {
                    self.series_form = Some(SeriesForm::new(&a, &clock));
                }
            }
            "cancel_series" => self.series_form = None,
            "update_series" => self.update_series(db, scope, credential, value).await?,
            "cancel_confirm" => self.confirm = None,
            "close" | "close_and_new" => {
                let and_new = name == "close_and_new";
                if and_new {
                    let companies = super::company::writable_companies(db, scope).await?;
                    if companies.is_empty() {
                        self.flash = Some((StatusKind::Error, super::NO_DESK.into()));
                        return Ok(None);
                    }
                }
                let activity = self.pages.activities.get(db, scope, self.id).await?;
                let input = json!({"id": self.id, "version": activity.version});
                match self
                    .submit(db, scope, credential, name, "core.activity.close", input)
                    .await?
                {
                    Ok(_) => {
                        self.flash = Some((
                            StatusKind::Success,
                            format!("“{}” marked done.", activity.title),
                        ));
                        if and_new {
                            let clock =
                                Clock::new(db, &self.pages, scope, self.zone.zone.as_deref())
                                    .await?;
                            let copy = self.pages.activities.follow_up(db, scope, self.id).await?;
                            self.dialog = Some(
                                Dialog::from_draft(db, &self.pages, scope, &clock, &copy).await?,
                            );
                        }
                    }
                    Err(Refusal::Fields(fields)) => {
                        self.flash = Some((StatusKind::Error, sentences(&fields)))
                    }
                    Err(Refusal::Message(message)) => {
                        self.flash = Some((StatusKind::Error, message))
                    }
                }
            }
            "delete" => {
                if self.confirm.take() != Some(Confirm::Delete) {
                    return Ok(None);
                }
                let activity = self.pages.activities.get(db, scope, self.id).await?;
                let input = json!({"id": self.id, "version": activity.version});
                match self
                    .submit(db, scope, credential, name, "core.activity.delete", input)
                    .await?
                {
                    Ok(_) => {
                        return Ok(Some(LiveBody {
                            redirect: Some("/activities".into()),
                            flash: Some((StatusKind::Success, "Activity deleted.".into())),
                            ..LiveBody::default()
                        }));
                    }
                    Err(Refusal::Fields(fields)) => {
                        self.flash = Some((StatusKind::Error, sentences(&fields)))
                    }
                    Err(Refusal::Message(message)) => {
                        self.flash = Some((StatusKind::Error, message))
                    }
                }
            }
            "close_modal" => self.dialog = None,
            "save_event" => {
                let pages = self.pages.shared();
                let Some(dialog) = &mut self.dialog else {
                    return Ok(None);
                };
                if dialog.submit_event() != name {
                    return Err(Error::Invalid);
                }
                if let Some(id) = dialog.submit(db, &pages, scope, credential, value).await? {
                    let message = dialog.created_message();
                    self.dialog = None;
                    return Ok(Some(LiveBody {
                        redirect: Some(format!("/activities/{id}")),
                        flash: Some((StatusKind::Success, message)),
                        ..LiveBody::default()
                    }));
                }
            }
            "clear-flash" => self.flash = None,
            _ => return Err(Error::Invalid),
        }
        Ok(None)
    }
}
