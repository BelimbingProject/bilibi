//! The draft mapping and the live events of one run.
use super::*;

impl Detail {
    /// The mapping from the form's current values.
    fn read_form(&mut self, value: &Value) {
        let (Some(run), Some(info)) = (&self.run, &self.info) else {
            return;
        };
        let Some(object) = value.as_object() else {
            return;
        };
        let form: HashMap<&str, &str> = object
            .iter()
            .filter_map(|(key, value)| {
                let key = key.strip_prefix("map[")?.strip_suffix(']')?;
                Some((key, value.as_str()?))
            })
            .collect();
        let column = |choice: &str| {
            choice
                .strip_prefix('c')
                .and_then(|index| index.parse::<usize>().ok())
                .and_then(|index| run.header.get(index).cloned())
        };
        let mut fields = Vec::new();
        for field in &info.fields {
            let choice = form
                .get(format!("f_{}", field.name).as_str())
                .copied()
                .unwrap_or("");
            let entry = if choice == FIXED {
                FieldMap {
                    field: field.name.clone(),
                    value: Some(
                        form.get(format!("v_{}", field.name).as_str())
                            .copied()
                            .unwrap_or(
                                if matches!(
                                    field.kind,
                                    Kind::Custom(bilibi_custom_fields::Kind::Boolean)
                                ) {
                                    "false"
                                } else {
                                    ""
                                },
                            )
                            .to_owned(),
                    ),
                    ..FieldMap::default()
                }
            } else if let Some(column) = column(choice) {
                FieldMap {
                    field: field.name.clone(),
                    column: Some(column),
                    parent_run: form
                        .get(format!("p_{}", field.name).as_str())
                        .and_then(|run| run.parse::<i64>().ok()),
                    ..FieldMap::default()
                }
            } else {
                continue;
            };
            fields.push(entry);
        }
        if let Some(draft) = &self.draft {
            fields.extend(
                draft
                    .fields
                    .iter()
                    .filter(|entry| {
                        !info.fields.iter().any(|field| field.name == entry.field)
                            && form.get(format!("f_{}", entry.field).as_str()).copied() != Some("")
                    })
                    .cloned(),
            );
        }
        self.draft = Some(Mapping {
            fields,
            source_key: if run.format == Format::Jsonl {
                self.draft
                    .as_ref()
                    .and_then(|mapping| mapping.source_key.clone())
            } else {
                form.get("source_key").copied().and_then(column)
            },
            duplicates: match form.get("duplicates").copied() {
                Some("update") => Policy::Update,
                Some("create") => Policy::Create,
                _ => Policy::Skip,
            },
        });
    }

    /// Runs one contract as the page's person; true when it went through.
    async fn submit(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &'static str,
        contract: &'static str,
        input: Value,
    ) -> Result<bool> {
        let call = Call {
            scope,
            credential,
            service: SERVICE,
            event,
            contract,
        };
        match self.pages.contracts.submit(db, &call, input).await {
            Ok(_) => {
                self.errors.clear();
                Ok(true)
            }
            Err(ContractError::Backend(
                error @ (Error::StepUpRequired { .. } | Error::Unauthorized),
            )) => Err(error),
            Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                self.say(StatusKind::Error, forbidden("change this import"));
                Ok(false)
            }
            Err(ContractError::InvalidInput(fields)) => {
                let mut mapped = FieldErrors::new();
                for (key, messages) in fields {
                    let field = key
                        .strip_prefix("mapping.fields.")
                        .and_then(|path| path.strip_suffix(".value"))
                        .and_then(|index| index.parse::<usize>().ok())
                        .and_then(|index| self.draft.as_ref()?.fields.get(index));
                    let key = field.map_or(key, |entry| format!("fields.{}", entry.field));
                    mapped.entry(key).or_default().extend(messages);
                }
                let fields = mapped;
                let general: Vec<String> = fields
                    .iter()
                    .filter(|(key, _)| {
                        !key.starts_with("fields.") && *key != "source_key" && *key != "duplicates"
                    })
                    .flat_map(|(key, messages)| {
                        messages.iter().map(move |message| match key.as_str() {
                            "company" | "company_id" | "run_id" => message.clone(),
                            key => format!("{}: {message}", key.replace('_', " ")),
                        })
                    })
                    .collect();
                self.errors = fields;
                self.say(
                    StatusKind::Error,
                    if general.is_empty() {
                        "The mapping needs fixing first; see the fields marked below.".to_owned()
                    } else {
                        general.join(" ")
                    },
                );
                Ok(false)
            }
            Err(ContractError::Backend(Error::Conflict | Error::Stale { .. })) => {
                self.say(StatusKind::Error, bilibi_ui::stale_record());
                Ok(false)
            }
            Err(ContractError::NotFound | ContractError::Backend(Error::NotFound)) => {
                self.say(StatusKind::Error, "This import no longer exists.");
                Ok(false)
            }
            Err(_) => {
                self.say(
                    StatusKind::Error,
                    "Imports are unavailable right now; nothing was changed.",
                );
                Ok(false)
            }
        }
    }

    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        let event = get("type").ok_or(Error::Invalid)?;
        match event {
            "map" => {
                self.read_form(value);
                self.rows_changed = false;
            }
            "preview" | "start" => {
                let (Some(run), Some(mapping)) = (&self.run, &self.draft) else {
                    return Ok(());
                };
                let input = json!({"run_id": run.id, "version": run.version, "mapping": mapping});
                let rows = row_count_text(run.row_count);
                self.confirm = None;
                let (event, contract) = if event == "preview" {
                    ("preview", "base.bulk_data.import.preview")
                } else {
                    ("start", "base.bulk_data.import.start")
                };
                if self
                    .submit(db, scope, credential, event, contract, input)
                    .await?
                {
                    self.state.filters.insert("pass".into(), "latest".into());
                    self.state.put_page(None);
                    self.say(
                        StatusKind::Success,
                        if event == "preview" {
                            format!("Checking {rows}.")
                        } else {
                            format!("Importing {rows}.")
                        },
                    );
                }
            }
            "request_cancel"
                if self.run.as_ref().is_some_and(|run| {
                    matches!(run.state, RunState::Running | RunState::Paused) && is_run(run)
                }) =>
            {
                self.flash = None;
                self.confirm = Some(Confirm::Cancel);
            }
            "request_undo"
                if self.run.as_ref().is_some_and(|run| {
                    matches!(run.state, RunState::Completed | RunState::Cancelled)
                        || (run.state == RunState::Undoing && (run.stopped || run.held))
                }) =>
            {
                self.flash = None;
                self.confirm = Some(Confirm::Undo);
            }
            "request_cancel" | "request_undo" => {}
            "dismiss_confirm" => self.confirm = None,
            "pause" => {
                self.confirm = None;
                let Some(run) = &self.run else { return Ok(()) };
                let running = is_run(run);
                let input = json!({"run_id": run.id, "version": run.version});
                if self
                    .submit(
                        db,
                        scope,
                        credential,
                        "pause",
                        "base.bulk_data.import.pause",
                        input,
                    )
                    .await?
                {
                    self.say(
                        StatusKind::Info,
                        if running {
                            "Import paused."
                        } else {
                            "Check paused."
                        },
                    );
                }
            }
            "resume" => {
                self.confirm = None;
                let Some(run) = &self.run else { return Ok(()) };
                let running = is_run(run);
                let input = json!({"run_id": run.id, "version": run.version});
                if self
                    .submit(
                        db,
                        scope,
                        credential,
                        "resume",
                        "base.bulk_data.import.resume",
                        input,
                    )
                    .await?
                {
                    self.say(
                        StatusKind::Success,
                        if running {
                            "Import resumed."
                        } else {
                            "Check resumed."
                        },
                    );
                }
            }
            "cancel" => {
                let Some(run) = &self.run else { return Ok(()) };
                let running = is_run(run);
                if running != matches!(self.confirm.take(), Some(Confirm::Cancel)) {
                    return Ok(());
                }
                let input = json!({"run_id": run.id, "version": run.version});
                if self
                    .submit(
                        db,
                        scope,
                        credential,
                        "cancel",
                        "base.bulk_data.import.cancel",
                        input,
                    )
                    .await?
                {
                    self.say(
                        StatusKind::Success,
                        if running {
                            "Import stopped."
                        } else {
                            "Check stopped. File returned to draft."
                        },
                    );
                }
            }
            "undo" => {
                self.confirm = None;
                let Some(run) = &self.run else { return Ok(()) };
                let input = json!({"run_id": run.id, "version": run.version});
                if self
                    .submit(
                        db,
                        scope,
                        credential,
                        "undo",
                        "base.bulk_data.import.undo",
                        input,
                    )
                    .await?
                {
                    self.state.filters.insert("pass".into(), "run".into());
                    self.state.filters.insert("undo".into(), "left".into());
                    self.state.put_page(None);
                    self.say(StatusKind::Success, "Undo started.");
                }
            }
            "apply_mapping" => {
                let chosen = params::form_values_checked(value, "saved", params::FIELD_LIMIT)
                    .map_err(Error::refused)?
                    .get("id")
                    .and_then(|id| id.parse::<i64>().ok());
                let client = db.get().await?;
                let run = self.pages.bulk.run(&**client, scope, self.id).await?;
                let at = self.pages.bulk.run_scope(&**client, scope, &run).await?;
                let viewer = at.as_ref().unwrap_or(scope);
                let saved = if run.state.open() && !run.erased {
                    match self
                        .pages
                        .bulk
                        .mappings(&**client, viewer, &run.record_type, Some(&run.header))
                        .await
                    {
                        Ok(mappings) => mappings.into_iter().find(|saved| Some(saved.id) == chosen),
                        Err(Error::Forbidden | Error::NotFound) => None,
                        Err(error) => return Err(error),
                    }
                } else {
                    None
                };
                match saved {
                    Some(saved) => {
                        let info = match self
                            .pages
                            .bulk
                            .record_type(&**client, viewer, &run.record_type)
                            .await
                        {
                            Ok(info) => info,
                            Err(Error::Forbidden | Error::NotFound) => {
                                self.say(
                                    StatusKind::Info,
                                    "This saved mapping is no longer available.",
                                );
                                return Ok(());
                            }
                            Err(error) => return Err(error),
                        };
                        let mut mapping = saved.mapping;
                        redact_draft(&mut mapping, &info, None);
                        // Keep the parent imports this run already names.
                        if let Some(draft) = &self.draft {
                            for entry in &mut mapping.fields {
                                entry.parent_run = draft
                                    .fields
                                    .iter()
                                    .find(|old| old.field == entry.field)
                                    .and_then(|old| old.parent_run);
                            }
                        }
                        let name = saved.name;
                        self.errors = mapping
                            .check(
                                &info.fields,
                                &[],
                                Some(&run.header),
                                !info.matches.is_empty(),
                            )
                            .err()
                            .unwrap_or_default();
                        self.info = Some(info);
                        self.draft = Some(mapping);
                        self.say(
                            if self.errors.is_empty() { StatusKind::Info } else { StatusKind::Error },
                            if self.errors.is_empty() { format!(
                                "Applied saved mapping {name}, so review before importing."
                            ) } else { format!("The saved mapping {name} needs fixing first; see the fields marked below.") },
                        );
                    }
                    None => self.say(StatusKind::Info, "Choose a saved mapping first."),
                }
            }
            "save_mapping" => {
                let name = params::form_values_checked(value, "save", params::FIELD_LIMIT)
                    .map_err(Error::refused)?
                    .get("name")
                    .map(|name| name.trim().to_owned())
                    .unwrap_or_default();
                let (Some(run), Some(draft)) = (&self.run, &self.draft) else {
                    return Ok(());
                };
                if name.is_empty() {
                    self.errors
                        .insert("name".into(), vec!["Name the mapping to save it.".into()]);
                    return Ok(());
                }
                let mut mapping = draft.clone();
                for entry in &mut mapping.fields {
                    entry.parent_run = None;
                }
                let input = json!({"run_id": run.id, "record_type": run.record_type, "name": name, "mapping": mapping});
                if self
                    .submit(
                        db,
                        scope,
                        credential,
                        "save_mapping",
                        "base.bulk_data.mapping.save",
                        input,
                    )
                    .await?
                {
                    self.say(
                        StatusKind::Success,
                        format!(
                            "Saved the mapping {name}. It is offered for files with these columns."
                        ),
                    );
                }
            }
            FILTERS_FORM => self.state.apply_filters(
                &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ),
            "page" => self.state.put_page(get("page")),
            "grid" => match self.columns.handle(
                &params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ) {
                ColumnsOutcome::Sort(_) => return Err(Error::Invalid),
                ColumnsOutcome::Update | ColumnsOutcome::Noop => self.rows_changed = false,
            },
            "clear-flash" => dismiss(&mut self.flash, get("key")),
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
}

impl LiveState<Scope, Error> for Detail {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            self.rows_changed = true;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.state =
                        ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)?
                }
                LiveInput::Event(value) => {
                    self.event(request.db, request.scope, request.credential, value)
                        .await?
                }
            }
            let html = self.render(request.db, request.scope).await?;
            Ok(LiveBody {
                html,
                query: self.state.to_params(),
                ..LiveBody::default()
            })
        })
    }
    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![Subscription {
            receiver: self.pages.bulk.subscribe(),
        }]
    }
}
