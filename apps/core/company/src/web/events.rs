//! The business events of the company pages.
use super::*;

impl CompanyPage {
    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<Option<String>> {
        let get = |key| value.get(key).and_then(Value::as_str).unwrap_or("");
        match get("type") {
            "grid" if self.operation == "list" => {
                let query = self.query();
                let values = PageColumns::event_values(value)?;
                if let bilibi_grid::page_columns::Outcome::Sort(field) = self
                    .columns
                    .handle(
                        db,
                        scope,
                        &values,
                        bilibi_grid::ViewCaller {
                            contracts: &self.contracts,
                            credential,
                            service: "core/company.pages",
                            event: "grid",
                            query,
                        },
                    )
                    .await?
                {
                    self.sort(&field)?;
                }
            }
            "departments_grid" if self.operation == "detail" => {
                let values =
                    bilibi_ui::params::string_values_checked(value, bilibi_ui::params::FIELD_LIMIT)
                        .map_err(Error::refused)?;
                self.departments_columns.handle(db, scope, &values).await;
            }
            "children_grid" if self.operation == "detail" => {
                let values =
                    bilibi_ui::params::string_values_checked(value, bilibi_ui::params::FIELD_LIMIT)
                        .map_err(Error::refused)?;
                self.children_columns.handle(db, scope, &values).await;
            }
            "sort" => self.sort(if get("sort").is_empty() {
                get("field")
            } else {
                get("sort")
            })?,
            "filters" if self.operation == "list" => {
                let mut posted = HashMap::new();
                for (key, field) in [
                    ("filters[search]", "search"),
                    ("filters[status_filter]", "status"),
                    ("filters[own_filter]", "own"),
                    ("filters[relationship_filter]", "relationship"),
                    ("filters[perPage]", "perPage"),
                ] {
                    if let Some(value) = value.get(key).and_then(Value::as_str) {
                        posted.insert(field.into(), value.into());
                    }
                }
                self.params.apply_filters(&posted);
                self.apply_field_filters(value);
            }
            "page" if self.operation == "list" => self.params.put_page(Some(get("page"))),
            "field_filter_remove" if self.operation == "list" => {
                if let Ok(index) = get("index").parse::<usize>() {
                    if index < self.field_filters.len() {
                        self.field_filters.remove(index);
                    }
                }
                self.params.page = 1;
            }
            "clear_filters" if self.operation == "list" => {
                self.field_filters.clear();
                self.filter_notice.clear();
                self.params.reset_filters();
            }
            "save_field" | "save_contributed_field" if self.operation == "detail" => {
                let id = get("id").parse().map_err(|_| Error::Invalid)?;
                let field = get("field").to_owned();
                let version = get("version").parse::<i64>().map_err(|_| Error::Invalid)?;
                let event = get("type");
                let allowed = if event == "save_field" {
                    crate::FACTS.contains(&field.as_str())
                } else {
                    crate::field_contributions::field(&field)
                        .map_err(|_| Error::Internal)?
                        .is_some()
                };
                if self.id != Some(id) || !allowed {
                    return Err(Error::Invalid);
                }
                let mut fields = serde_json::Map::new();
                let submitted = get("value");
                fields.insert(
                    field.clone(),
                    if submitted.is_empty() {
                        Value::Null
                    } else {
                        Value::String(submitted.into())
                    },
                );
                let input = serde_json::json!({
                    "company_id": id,
                    "version": version,
                    "fields": fields,
                });
                let result = self
                    .contracts
                    .submit(
                        db,
                        &Call {
                            scope,
                            credential,
                            service: "core/company.pages",
                            event,
                            contract: "core.company.update",
                        },
                        input,
                    )
                    .await;
                let label = Self::fact_label(&field);
                let status = self.field_commit_status(&label, submitted, result)?;
                self.set_status(field, status);
            }
            "save_custom_field" if self.operation == "detail" => {
                let id = get("id").parse().map_err(|_| Error::Invalid)?;
                let field = get("field").to_owned();
                let version = get("version").parse::<i64>().map_err(|_| Error::Invalid)?;
                let Some(key) = field.strip_prefix("cf_").map(str::to_owned) else {
                    return Err(Error::Invalid);
                };
                if self.id != Some(id) {
                    return Err(Error::Invalid);
                }
                let submitted = get("value");
                // Several choices travel as `values` (the shared editor joins
                // its ticks with commas), every other kind as `value`.
                let definition = self.custom_definition(db, scope, &key).await?;
                let several = definition
                    .as_ref()
                    .is_some_and(|d| d.kind == bilibi_custom_fields::Kind::Choices);
                let label = definition
                    .as_ref()
                    .map(|d| d.label.clone())
                    .unwrap_or_else(|| key.replace('_', " "));
                let pair = if several {
                    let codes = bilibi_custom_fields::codes_value([submitted]);
                    serde_json::json!({"key": key, "values": if codes.is_null() { serde_json::json!([]) } else { codes }})
                } else {
                    serde_json::json!({"key": key, "value": submitted})
                };
                self.save_custom(
                    db, scope, credential, &field, &label, submitted, pair, version,
                )
                .await?;
            }
            "custom_reference_search" if self.operation == "detail" => {
                self.read_reference_queries(db, scope, value).await?;
            }
            views::CUSTOM_PICK if matches!(self.operation, "detail" | "create") => {
                let name = get("key").to_owned();
                if !name.starts_with("cf_") {
                    return Err(Error::Invalid);
                }
                self.pick_reference(db, scope, credential, &name, get("record"))
                    .await?;
            }
            views::CUSTOM_CLEAR if matches!(self.operation, "detail" | "create") => {
                let name = get("key").to_owned();
                if !name.starts_with("cf_") {
                    return Err(Error::Invalid);
                }
                self.custom_pickers.queries.remove(&name);
                self.custom_pickers.hits.remove(&name);
                if self.operation == "detail" {
                    let key = name.strip_prefix("cf_").ok_or(Error::Invalid)?;
                    let label = self
                        .custom_definition(db, scope, key)
                        .await?
                        .map(|d| d.label)
                        .unwrap_or_else(|| key.replace('_', " "));
                    let version = self.current_version(db, scope).await?;
                    self.save_custom(
                        db,
                        scope,
                        credential,
                        &name,
                        &label,
                        "",
                        serde_json::json!({"key": key, "value": null}),
                        version,
                    )
                    .await?;
                } else {
                    self.custom_pickers.chosen.remove(&name);
                    self.form.remove(&name);
                }
            }
            "time_zone_search" if self.operation == "detail" => {
                if !self.zone_changing {
                    return Ok(None);
                }
                let fields = bilibi_ui::params::form_values_checked(
                    value,
                    views::ZONE_FORM,
                    bilibi_ui::params::FIELD_LIMIT,
                )
                .map_err(Error::refused)?;
                let query = fields.get("zone_search").cloned().unwrap_or_default();
                self.zone_query = query.chars().take(64).collect();
            }
            "change_time_zone" if self.operation == "detail" => {
                self.close_parent_picker();
                self.zone_changing = true;
            }
            "keep_time_zone" if self.operation == "detail" => {
                self.close_zone_picker();
                self.statuses = CommitStates::default();
            }
            "pick_time_zone" | "clear_time_zone" if self.operation == "detail" => {
                let id = self.id.ok_or(Error::Invalid)?;
                let zone = if get("type") == "pick_time_zone" {
                    Some(get("record"))
                } else {
                    None
                };
                let call = Call {
                    scope,
                    credential,
                    service: "core/company.pages",
                    event: get("type"),
                    contract: crate::time_zone::SET,
                };
                let status = match self
                    .contracts
                    .submit(
                        db,
                        &call,
                        serde_json::json!({"company_id": id, "time_zone": zone}),
                    )
                    .await
                {
                    Ok(_) => CommitStatus::Saved,
                    Err(bilibi_agent_api::Error::Backend(Error::Unauthorized)) => {
                        return Err(Error::Unauthorized);
                    }
                    Err(
                        bilibi_agent_api::Error::Forbidden
                        | bilibi_agent_api::Error::Backend(Error::Forbidden | Error::NotFound),
                    ) => self.set_edit_denied(),
                    Err(bilibi_agent_api::Error::InvalidInput(_)) => {
                        CommitStatus::Error("Choose a time zone from the list.".into())
                    }
                    Err(_) => CommitStatus::failure(),
                };
                self.close_zone_picker();
                self.set_status("time_zone", status);
            }
            "save_legal_entity_type" | "save_structured_field" if self.operation == "detail" => {
                let id = get("id").parse().map_err(|_| Error::Invalid)?;
                if self.id != Some(id) {
                    return Err(Error::Invalid);
                }
                let field = match get("type") {
                    "save_legal_entity_type" => "legal_entity_type_id",
                    _ if get("field") == "scope_activities" => "scope_activities",
                    _ => return Err(Error::Invalid),
                };
                let label = Self::fact_label(field);
                let raw = get("value");
                let value = if raw.trim().is_empty() {
                    Ok(Value::Null)
                } else if field == "legal_entity_type_id" {
                    raw.parse::<i64>()
                        .map(Value::from)
                        .map_err(|_| "is not valid")
                } else {
                    serde_json::from_str::<Value>(raw)
                        .ok()
                        .filter(|v| v.is_object() || v.is_array())
                        .ok_or("must be a valid JSON object")
                };
                let value = match value {
                    Ok(value) => value,
                    Err(reason) => {
                        self.set_status(field, CommitStatus::refusal(&label, raw, &[reason]));
                        return Ok(None);
                    }
                };
                let Ok(version) = get("version").parse::<i64>() else {
                    self.set_status(
                        field,
                        CommitStatus::refusal(
                            &label,
                            raw,
                            &["could not be saved; reload the page and try again"],
                        ),
                    );
                    return Ok(None);
                };
                let event = get("type").to_owned();
                let result = self
                    .contracts
                    .submit(
                        db,
                        &Call {
                            scope,
                            credential,
                            service: "core/company.pages",
                            event: &event,
                            contract: "core.company.update",
                        },
                        serde_json::json!({
                            "company_id": id,
                            "version": version,
                            "fields": {(field): value},
                        }),
                    )
                    .await;
                let status = self.field_commit_status(&label, raw, result)?;
                self.set_status(field, status);
            }
            "add_activity" | "request_remove_activity" | "remove_activity"
                if self.operation == "detail" =>
            {
                let id = self.id.ok_or(Error::Invalid)?;
                let client = db.get().await?;
                let row=client.query_one("SELECT scope_activities,version FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL", &[&scope.tenant(),&id]).await?;
                let value: Option<Value> = row.get(0);
                let version: i64 = row.get(1);
                let mut activities = match value {
                    None => Vec::new(),
                    Some(Value::Array(a)) => a,
                    _ => return Err(Error::Invalid),
                };
                if get("type") == "request_remove_activity" {
                    crate::organisation::authorize_record_target(
                        &**client,
                        scope,
                        id,
                        crate::UPDATE,
                    )
                    .await?;
                    let index: usize = get("index").parse().map_err(|_| Error::Invalid)?;
                    let activity = activities
                        .get(index)
                        .and_then(Value::as_str)
                        .ok_or(Error::Invalid)?;
                    self.pending_activity = Some((activity.into(), version));
                } else {
                    let (expected, submitted) = if get("type") == "add_activity" {
                        let activity = get("value").trim();
                        if activity.is_empty() {
                            self.set_status(
                                "scope_activities",
                                CommitStatus::refusal(
                                    "Business activities",
                                    "",
                                    &["cannot be blank"],
                                ),
                            );
                            return Ok(None);
                        }
                        if activity.chars().count() > 255 {
                            self.set_status(
                                "scope_activities",
                                CommitStatus::refusal(
                                    "Business activities",
                                    activity,
                                    &["must be 255 characters or fewer"],
                                ),
                            );
                            return Ok(None);
                        }
                        let Ok(expected) = get("version").parse::<i64>() else {
                            self.set_status(
                                "scope_activities",
                                CommitStatus::refusal(
                                    "Business activities",
                                    activity,
                                    &["could not be saved; reload the page and try again"],
                                ),
                            );
                            return Ok(None);
                        };
                        let item = Value::String(activity.into());
                        if !activities.contains(&item) {
                            activities.push(item);
                        }
                        (expected, activity.to_owned())
                    } else {
                        let (activity, version) =
                            self.pending_activity.take().ok_or(Error::Invalid)?;
                        activities.retain(|v| v.as_str() != Some(&activity));
                        (version, String::new())
                    };
                    let value = if activities.is_empty() {
                        Value::Null
                    } else {
                        Value::Array(activities)
                    };
                    db.release();
                    let event = get("type").to_owned();
                    let result = self
                        .contracts
                        .submit(
                            db,
                            &Call {
                                scope,
                                credential,
                                service: "core/company.pages",
                                event: &event,
                                contract: "core.company.update",
                            },
                            serde_json::json!({
                                "company_id": id,
                                "version": expected,
                                "fields": {"business_activities": value},
                            }),
                        )
                        .await;
                    let status = match result {
                        Ok(_) => CommitStatus::Saved,
                        Err(bilibi_agent_api::Error::Backend(Error::Unauthorized)) => {
                            return Err(Error::Unauthorized);
                        }
                        Err(bilibi_agent_api::Error::Backend(
                            Error::Conflict | Error::Stale { .. },
                        )) => CommitStatus::stale(bilibi_ui::stale_record()),
                        Err(
                            bilibi_agent_api::Error::Forbidden
                            | bilibi_agent_api::Error::Backend(Error::Forbidden | Error::NotFound),
                        ) => CommitStatus::Error(
                            "The activity was not saved: this company is read-only.".into(),
                        ),
                        Err(bilibi_agent_api::Error::InvalidInput(errors)) => {
                            Self::refusal_from_errors("Business activities", &submitted, errors)
                        }
                        Err(_) => CommitStatus::failure(),
                    };
                    self.set_status("scope_activities", status);
                }
            }
            "cancel_remove_activity" => self.pending_activity = None,
            "clear-flash" => self.notice = None,
            "request_lifecycle" if self.operation == "detail" => {
                let op: Operation = serde_json::from_value(Value::String(get("operation").into()))
                    .map_err(|_| Error::Invalid)?;
                let client = db.get().await?;
                let id = self.id.ok_or(Error::Invalid)?;
                let company = crate::lifecycle::preview(&**client, scope, id, op, None)
                    .await
                    .map_err(|error| match error {
                        crate::LifecycleError::Write(crate::WriteError::Access(error)) => error,
                        other => Error::refused(other),
                    })?;
                self.pending = Some(Pending {
                    operation: op,
                    version: company.version,
                    reason: String::new(),
                    error: String::new(),
                });
            }
            "cancel_lifecycle" => self.pending = None,
            "apply_lifecycle" if self.operation == "detail" => {
                let pending = self.pending.as_mut().ok_or(Error::Invalid)?;
                pending.reason = get("reason").into();
                let input = serde_json::json!({
                    "id": self.id.ok_or(Error::Invalid)?,
                    "version": pending.version,
                    "operation": pending.operation,
                    "reason": pending.reason,
                });
                let call = Call {
                    scope,
                    credential,
                    service: "core/company.pages",
                    event: "apply_lifecycle",
                    contract: "core.company.company.change_status",
                };
                match self.contracts.submit(db, &call, input).await {
                    Ok(_) => {
                        self.pending = None;
                        self.statuses = CommitStates::default();
                        self.set_notice(StatusKind::Success, "Company status changed.");
                    }
                    Err(bilibi_agent_api::Error::Backend(Error::Unauthorized)) => {
                        return Err(Error::Unauthorized);
                    }
                    Err(bilibi_agent_api::Error::InvalidInput(errors)) => {
                        pending.error =
                            errors.into_values().flatten().collect::<Vec<_>>().join(" ");
                    }
                    Err(bilibi_agent_api::Error::Forbidden) => {
                        pending.error =
                            "You no longer have permission to change this company.".into();
                    }
                    Err(error) => pending.error = error.to_string(),
                }
            }
            "parent_search" if self.operation == "detail" => {
                if !self.parent_changing {
                    return Ok(None);
                }
                let fields = bilibi_ui::params::form_values_checked(
                    value,
                    views::PARENT_FORM,
                    bilibi_ui::params::FIELD_LIMIT,
                )
                .map_err(Error::refused)?;
                let query = fields.get("parent_search").cloned().unwrap_or_default();
                self.parent_query = query.chars().take(100).collect();
            }
            "pick_parent" if matches!(self.operation, "detail" | "create") => {
                let id: i64 = get("record")
                    .strip_prefix("company:")
                    .and_then(|id| id.parse().ok())
                    .filter(|id| *id > 0)
                    .ok_or(Error::Invalid)?;
                if self.operation == "detail" {
                    self.save_parent(db, scope, credential, "pick_parent", Some(id))
                        .await?;
                } else {
                    self.parent_chosen = self
                        .records
                        .resolve(
                            db,
                            scope,
                            &[bilibi_records::Reference::new("company", id.to_string())],
                        )
                        .await?
                        .into_iter()
                        .next()
                        .and_then(|chosen| Some((chosen.id.parse().ok()?, chosen.label?)));
                    self.errors.retain(|e| e.field != "parent_id");
                    self.parent_query.clear();
                    self.parent_hits.clear();
                }
            }
            "clear_parent" if self.operation == "create" => self.parent_chosen = None,
            "change_parent" if self.operation == "detail" => {
                self.close_zone_picker();
                self.parent_changing = true;
            }
            "keep_parent" if self.operation == "detail" => {
                self.close_parent_picker();
                self.statuses = CommitStates::default();
            }
            "remove_parent" if self.operation == "detail" => {
                self.save_parent(db, scope, credential, "remove_parent", None)
                    .await?;
            }
            "validate_company"
            | "duplicate_grid"
            | "cancel_duplicate_create"
            | "duplicate_reason"
            | "create_company"
            | "confirm_create_anyway" => {
                return self.create_event(db, scope, credential, value).await;
            }
            _ => return Err(Error::Invalid),
        }
        Ok(None)
    }
}
impl LiveState<Scope, Error> for CompanyPage {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {
                    if self.operation == "detail" {
                        if let Some(id) = self.id {
                            let archived = {
                                let client = request.db.get().await?;
                                crate::detail(&**client, request.scope, id)
                                    .await?
                                    .0
                                    .archived()
                            };
                            request.db.release();
                            if archived {
                                self.statuses.clear();
                            }
                        }
                    }
                }
                LiveInput::Params(values) => {
                    if self.operation == "detail" {
                        let next_tab = detail::parse_tab(values);
                        if next_tab != self.tab {
                            self.tab = next_tab;
                            self.statuses = CommitStates::default();
                        }
                        self.notice = None;
                    } else {
                        self.params = list_state(values, &self.custom_sorts)?;
                        self.field_filters = filter_drafts(values);
                        self.filter_notice = filter_notice(values);
                        self.columns
                            .from_params(request.db, request.scope, values)
                            .await?;
                    }
                }
                LiveInput::Event(value) => {
                    if let Some(url) = self
                        .event(request.db, request.scope, request.credential, value)
                        .await?
                    {
                        return Ok(LiveBody {
                            redirect: Some(url),
                            flash: self.landing.take(),
                            ..LiveBody::default()
                        });
                    }
                }
            }
            // After the event, so nothing asked before its write answers here.
            bilibi_database::page_load::redraw(self.draw(request.db, request.scope)).await
        })
    }
    fn panels(&self) -> Vec<PanelSpec> {
        if self.operation != "detail" {
            return Vec::new();
        }
        self.mounted_panels.clone()
    }
}
