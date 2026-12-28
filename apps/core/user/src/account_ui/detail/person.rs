//! The Person fact of `/users/{id}`: a read-first fact whose editor searches
//! Contacts as you type (`InlinePicker`), so any Contact can be found however
//! many there are. The owner's list decides who is offered, the account
//! binder still proves and locks the chosen Person on save.
use super::*;

impl Detail {
    /// The Person fact: editable when the reader may change the account and
    /// list Contacts, a link to the Contact when read-only.
    pub(super) fn person_fact(
        &self,
        scope: &Scope,
        loaded: &Loaded,
        words: &bilibi_grid::RecordWords,
    ) -> Result<Html> {
        let account = &loaded.account;
        let person_value = account
            .links
            .person
            .map(|id| id.get().to_string())
            .unwrap_or_default();
        let label = words.get(&crate::record_fields::PERSON_ID);
        // A link only when the fact is read-only, since an editable fact's
        // display is the editor's trigger.
        let editable = loaded.can_edit() && loaded.persons.is_some();
        let display = match (&loaded.person, account.links.person) {
            (Some((name, retired)), Some(id)) => {
                let mut html = if editable {
                    Html::text(name)
                } else {
                    render(&RecordLink {
                        workspace: self.framed,
                        kind: "core/person",
                        record_id: &id.get().to_string(),
                        href: &format!("/contacts/{}", id.get()),
                        class: "text-link hover:underline",
                        body: Html::text(name),
                    })?
                };
                if *retired {
                    html.push(&render(&Muted { text: " (retired)" })?);
                }
                html
            }
            _ => render(&Muted { text: "None" })?,
        };
        let editing = editable && self.person_search.is_some();
        render(&InlinePicker {
            id: "user-person".into(),
            label: label.into(),
            form_id: "user-person-form".into(),
            search_name: "person[search]".into(),
            display,
            editable,
            editing,
            query: self
                .person_search
                .as_ref()
                .map(|(text, _)| text.clone())
                .unwrap_or_default(),
            placeholder: loaded
                .person
                .as_ref()
                .map(|(name, _)| name.clone())
                .unwrap_or_default(),
            selected: person_value,
            hits: if editing {
                loaded
                    .persons
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .map(|choice| PickerHit {
                        value: choice.id.get().to_string(),
                        label: choice.label.clone(),
                        kind_label: String::new(),
                        instant: None,
                    })
                    .collect()
            } else {
                Vec::new()
            },
            open_event: "open_person".into(),
            search_event: "search_person".into(),
            // Your own link ends your session, so only you raise that event.
            pick_event: if scope.user() == self.id {
                LINK_SELF.into()
            } else {
                "pick_person".into()
            },
            clear_event: if account.links.person.is_some() {
                "request_unlink".into()
            } else {
                String::new()
            },
            clear_label: format!("Unlink {label}"),
            cancel_event: "cancel_person".into(),
            key: String::new(),
            status: self.statuses.get("person"),
        })
    }

    /// Opens, searches, cancels or saves the picker.
    pub(super) async fn person_event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        match event(value)? {
            "open_person" => {
                if self.pages.allowed(db, scope, UPDATE).await?
                    && self.pages.allowed(db, scope, bilibi_person::LIST).await?
                {
                    let version = self.pages.users.account(db, scope, self.id).await?.version;
                    self.person_search = Some((String::new(), version));
                }
            }
            "search_person" => {
                if let Some((text, _)) = &mut self.person_search {
                    let form =
                        bilibi_ui::params::form_values_checked(value, "person", PERSON_SEARCH_MAX)
                            .map_err(Error::refused)?;
                    *text = form.get("search").cloned().unwrap_or_default();
                }
            }
            "cancel_person" => self.person_search = None,
            _ => self.pick_person(db, scope, credential, value).await?,
        }
        Ok(())
    }

    /// The Person the reader picked: `record` is its id, and the account is
    /// saved at the version the picker opened on.
    async fn pick_person(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        // A pick without an open picker, or a second pick, is stale.
        let Some((_, version)) = self.person_search.take() else {
            return Ok(());
        };
        let person = value
            .get("record")
            .and_then(Value::as_str)
            .and_then(|record| record.trim().parse().ok())
            .and_then(|id| bilibi_party_ids::PersonId::new(id).ok())
            .ok_or(Error::Invalid)?;
        let call = Call {
            scope,
            credential,
            service: "core/user.pages",
            event: event(value)?,
            contract: UPDATE_ACCOUNT,
        };
        let result = self
            .pages
            .submit_person_link(db, &call, self.id, version, Some(person))
            .await;
        // A refusal names the Person as the reader may see them, else by number.
        let name = match &result {
            Err(ContractError::InvalidInput(_) | ContractError::Backend(Error::NotFound)) => {
                match self.pages.users.persons.read(db, scope, person).await {
                    Ok(person) => person.name,
                    Err(_) => format!("Person {}", person.get()),
                }
            }
            _ => String::new(),
        };
        self.fact_outcome("person", "Person", &name, result)
    }
}
