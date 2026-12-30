//! Creating a company: the form's events and the duplicate review.
use super::*;

impl CompanyPage {
    fn create_errors(&mut self, fields: BTreeMap<String, Vec<String>>) {
        if fields.keys().any(|field| field != "create_anyway") {
            self.confirming_duplicate = false;
        }
        self.errors = fields
            .into_iter()
            .flat_map(|(field, messages)| {
                messages
                    .into_iter()
                    .map(move |message| FieldError::new_owned(field.clone(), message))
            })
            .collect();
    }

    pub(super) fn clear_duplicate_review(&mut self) {
        self.confirming_duplicate = false;
        self.duplicate_candidates.clear();
        self.duplicate_likely = false;
        self.duplicate_review_input = None;
    }

    fn show_duplicate_review(&mut self, review: &Value, input: Value) {
        self.duplicate_review_revision += 1;
        let facts = &review["results"][0]["preview"]["result"];
        self.duplicate_likely = facts["duplicates_likely"].as_bool().unwrap_or(false);
        self.duplicate_review_input = self.duplicate_likely.then_some(input);
        if !self.duplicate_likely {
            self.confirming_duplicate = false;
        }
        self.duplicate_candidates =
            serde_json::from_value(facts["duplicate_candidates"].clone()).unwrap_or_default();
    }

    async fn submit_create(
        &mut self,
        db: &mut Db,
        call: &Call<'_>,
        input: Value,
    ) -> Result<Option<String>> {
        let result = self.contracts.submit(db, call, input).await;
        match result {
            Ok(result) => {
                let id = result["result"]["record"]["id"]
                    .as_i64()
                    .ok_or(Error::Internal)?;
                self.landing.put(StatusKind::Success, "Company created.");
                Ok(Some(format!("/companies/{id}")))
            }
            Err(bilibi_agent_api::Error::Backend(Error::Unauthorized)) => Err(Error::Unauthorized),
            Err(
                bilibi_agent_api::Error::Forbidden
                | bilibi_agent_api::Error::Backend(Error::Forbidden),
            ) => {
                self.landing.put(
                    StatusKind::Error,
                    "You no longer have permission to create companies.",
                );
                Ok(Some("/companies".into()))
            }
            Err(bilibi_agent_api::Error::InvalidInput(fields)) => {
                self.create_errors(fields);
                Ok(None)
            }
            Err(_) => {
                self.set_notice(
                    StatusKind::Error,
                    "Could not create the company, so try again.",
                );
                Ok(None)
            }
        }
    }

    /// The events of the Create company form and its duplicate review.
    pub(super) async fn create_event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<Option<String>> {
        let get = |key| value.get(key).and_then(Value::as_str).unwrap_or("");
        match get("type") {
            "validate_company" if self.operation == "create" => {
                let old_name = self.form.get("name").cloned().unwrap_or_default();
                self.code_edited |= value
                    .get("code_edited")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mut values: HashMap<String, String> = value
                    .as_object()
                    .ok_or(Error::Invalid)?
                    .iter()
                    .filter_map(|(key, value)| {
                        value.as_str().map(|value| (key.clone(), value.to_owned()))
                    })
                    .filter(|(key, _)| key != "type")
                    .collect();
                values.extend(ticked(value, &self.form));
                let name = values.get("name").cloned().unwrap_or_default();
                let query = values
                    .get("parent[parent_search]")
                    .cloned()
                    .unwrap_or_default();
                if values != self.form {
                    self.clear_duplicate_review();
                }
                self.form = values;
                self.errors = create::new_company(&self.form).4;
                self.parent_query = query.chars().take(100).collect();
                self.read_reference_queries(db, scope, value).await?;
                if name != old_name && !self.code_edited {
                    let client = db.get().await?;
                    bilibi_authz::authorize_key(&**client, scope, crate::CREATE).await?;
                    let suggestion = if name.trim().is_empty() {
                        String::new()
                    } else {
                        crate::organisation::available_code(&**client, scope.tenant(), &name)
                            .await?
                    };
                    self.form.insert("code".into(), suggestion);
                }
            }
            "duplicate_grid" if self.operation == "create" => {
                let values =
                    bilibi_ui::params::string_values_checked(value, bilibi_ui::params::FIELD_LIMIT)
                        .map_err(Error::refused)?;
                self.duplicate_columns.handle(db, scope, &values).await;
            }
            "cancel_duplicate_create" => self.confirming_duplicate = false,
            "duplicate_reason" if self.operation == "create" => {
                self.duplicate_reason = get("reason").to_owned();
            }
            "create_company" | "confirm_create_anyway" if self.operation == "create" => {
                let anyway = get("type") == "confirm_create_anyway";
                if anyway
                    && (!self.confirming_duplicate
                        || get("key").parse::<u64>().ok() != Some(self.duplicate_review_revision))
                {
                    return Ok(None);
                }
                let client = db.get_mut().await?;
                if !anyway {
                    self.code_edited |= value
                        .get("code_edited")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let mut values: HashMap<String, String> = value
                        .as_object()
                        .ok_or(Error::Invalid)?
                        .iter()
                        .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.into())))
                        .filter(|(k, _)| k != "type" && k != "intent")
                        .collect();
                    values.extend(ticked(value, &self.form));
                    self.form = values;
                    self.duplicate_reason.clear();
                    self.clear_duplicate_review();
                }
                let definitions = crate::field_contributions::custom_fields()?
                    .active(
                        &**client,
                        scope,
                        crate::field_contributions::CUSTOM_RECORD_TYPE,
                    )
                    .await?;
                self.reconcile_custom(&definitions);
                match &self.parent_chosen {
                    Some((id, _)) => self.form.insert("parent_id".into(), id.to_string()),
                    None => self.form.remove("parent_id"),
                };
                // A record field posts the record its picker holds, as its id.
                for (name, chosen) in &self.custom_pickers.chosen {
                    self.form.insert(name.clone(), chosen.id.clone());
                }
                let (mut new, company_fields, activities, metadata, parse_errors) =
                    create::new_company(&self.form);
                if !self.code_edited {
                    new.code = None;
                }
                // A bad id or JSON object used to return before preview, so the
                // next submit reported only the next field. Preview the rest
                // and show every error together. Do not create, or treat a
                // duplicate review as success, while a local error remains.
                if !parse_errors.is_empty() {
                    self.confirming_duplicate = false;
                    self.clear_duplicate_review();
                }
                let parse_blocks = !parse_errors.is_empty();
                let input = create::operation_input(&new, &company_fields, activities, metadata)?;
                db.release();
                if anyway && self.duplicate_review_input.as_ref() != Some(&input) {
                    self.clear_duplicate_review();
                    self.set_notice(
                        StatusKind::Error,
                        "The company details changed. Review the possible duplicates again.",
                    );
                    return Ok(None);
                }
                let call = Call {
                    scope,
                    credential,
                    service: "core/company.pages",
                    event: if anyway {
                        "confirm_create_anyway"
                    } else {
                        "create_company"
                    },
                    contract: "core.company.create",
                };
                if anyway {
                    let mut override_input = input.clone();
                    override_input["create_anyway"] = serde_json::json!({
                        "candidate_ids": self.duplicate_candidates.iter().map(|row| row.id).collect::<Vec<_>>(),
                        "reason": self.duplicate_reason,
                    });
                    let redirect = self.submit_create(db, &call, override_input).await?;
                    if redirect.is_some() || !self.confirming_duplicate {
                        return Ok(redirect);
                    }
                }
                match self.contracts.preview(db, &call, input.clone()).await {
                    Ok(review)
                        if !parse_blocks
                            && review["valid"] == true
                            && review["results"][0]["valid"] == true =>
                    {
                        self.show_duplicate_review(&review, input.clone());
                        if !anyway {
                            if self.duplicate_likely {
                                self.confirming_duplicate = get("intent") == "anyway";
                            } else {
                                let redirect = self.submit_create(db, &call, input.clone()).await?;
                                if redirect.is_some()
                                    || !self
                                        .errors
                                        .iter()
                                        .any(|error| error.field == "create_anyway")
                                {
                                    return Ok(redirect);
                                }
                                if let Some(review) = self
                                    .contracts
                                    .preview(db, &call, input.clone())
                                    .await
                                    .ok()
                                    .filter(|review| review["valid"] == true)
                                {
                                    self.show_duplicate_review(&review, input.clone());
                                }
                            }
                        }
                    }
                    Ok(review) => {
                        self.create_errors(
                            serde_json::from_value(review["results"][0]["error"]["fields"].clone())
                                .unwrap_or_default(),
                        );
                        self.errors.extend(parse_errors);
                        if self.errors.is_empty() {
                            self.landing.put(
                                StatusKind::Error,
                                "You no longer have permission to create companies.",
                            );
                            return Ok(Some("/companies".into()));
                        }
                    }
                    Err(bilibi_agent_api::Error::Backend(Error::Unauthorized)) => {
                        return Err(Error::Unauthorized);
                    }
                    Err(
                        bilibi_agent_api::Error::Forbidden
                        | bilibi_agent_api::Error::Backend(Error::Forbidden),
                    ) => {
                        self.landing.put(
                            StatusKind::Error,
                            "You no longer have permission to create companies.",
                        );
                        return Ok(Some("/companies".into()));
                    }
                    Err(bilibi_agent_api::Error::InvalidInput(fields)) => {
                        self.create_errors(fields);
                        self.errors.extend(parse_errors);
                    }
                    Err(_) => {
                        self.errors = parse_errors;
                        self.set_notice(
                            StatusKind::Error,
                            "The company could not be reviewed. Try again.",
                        );
                    }
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(None)
    }
}
