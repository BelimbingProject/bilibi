//! The page state's pickers, field statuses, reference reads and notices.
use super::*;

impl CompanyPage {
    pub(super) fn close_zone_picker(&mut self) {
        self.zone_changing = false;
        self.zone_query.clear();
    }
    pub(super) fn close_parent_picker(&mut self) {
        self.parent_changing = false;
        self.parent_query.clear();
        self.parent_hits.clear();
    }
    pub(super) fn set_status(&mut self, field: impl Into<String>, status: CommitStatus) {
        self.statuses = CommitStates::default();
        self.statuses.put(field, status);
    }
    pub(super) fn refusal_from_errors(
        label: &str,
        submitted: &str,
        errors: BTreeMap<String, Vec<String>>,
    ) -> CommitStatus {
        let reasons: Vec<String> = errors.into_values().flatten().collect();
        let refs: Vec<&str> = reasons.iter().map(String::as_str).collect();
        CommitStatus::refusal(label, submitted, &refs)
    }
    pub(super) fn fact_label(field: &str) -> String {
        if let Some(def) = fields::ALL.iter().find(|f| f.id == field) {
            return def.label.to_owned();
        }
        if field == "revenue" {
            return "Revenue".into();
        }
        crate::field_contributions::field(field)
            .ok()
            .flatten()
            .map(|(_, def)| def.label.to_owned())
            .unwrap_or_else(|| field.replace('_', " "))
    }
    pub(super) fn field_commit_status(
        &mut self,
        label: &str,
        submitted: &str,
        result: bilibi_agent_api::Result<Value>,
    ) -> Result<CommitStatus> {
        Ok(match result {
            Ok(_) => CommitStatus::Saved,
            Err(bilibi_agent_api::Error::Backend(Error::Unauthorized)) => {
                return Err(Error::Unauthorized);
            }
            Err(
                bilibi_agent_api::Error::Forbidden
                | bilibi_agent_api::Error::Backend(Error::Forbidden | Error::NotFound),
            ) => self.set_edit_denied(),
            Err(bilibi_agent_api::Error::Backend(Error::Conflict | Error::Stale { .. })) => {
                CommitStatus::stale(bilibi_ui::stale_record())
            }
            Err(bilibi_agent_api::Error::InvalidInput(errors)) => {
                Self::refusal_from_errors(label, submitted, errors)
            }
            Err(bilibi_agent_api::Error::Backend(Error::Invalid)) => CommitStatus::refusal(
                label,
                submitted,
                &["is not valid; check its format, length and references"],
            ),
            Err(_) => CommitStatus::failure(),
        })
    }
    pub(super) fn reconcile_custom(&mut self, definitions: &[bilibi_custom_fields::Definition]) {
        let active: std::collections::BTreeSet<String> = definitions
            .iter()
            .map(|d| format!("cf_{}", d.key))
            .collect();
        self.form.retain(|name, _| {
            let field = name
                .strip_prefix("custom_reference[")
                .or_else(|| name.strip_prefix("custom_reference_search["))
                .and_then(|field| field.strip_suffix(']'))
                .unwrap_or(name);
            !field.starts_with("cf_") || active.contains(field.strip_suffix("[]").unwrap_or(field))
        });
        self.custom_pickers
            .chosen
            .retain(|name, _| active.contains(name));
        self.custom_pickers
            .queries
            .retain(|name, _| active.contains(name));
        self.custom_pickers
            .hits
            .retain(|name, _| active.contains(name));
        self.errors.retain(|error| {
            !error.field.starts_with("cf_") || active.contains(error.field.as_ref())
        });
    }

    /// Companies whose name contains `query`, without this company itself.
    /// On the detail page, an open empty picker shows the first 20 active
    /// companies so the dropdown opens immediately like Jurisdiction.
    pub(super) async fn search_parents(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        self.parent_hits = if self.parent_query.trim().is_empty() {
            if self.operation == "detail" && self.parent_changing {
                let references = {
                    let client = db.get().await?;
                    client
                        .query(
                            "SELECT id FROM companies WHERE tenant_id=$1 AND deleted_at IS NULL AND status <> 'archived' AND ($2::bigint IS NULL OR id <> $2) ORDER BY name, id LIMIT 20",
                            &[&scope.tenant(), &self.id],
                        )
                        .await?
                        .into_iter()
                        .map(|row| {
                            let id: i64 = row.get(0);
                            bilibi_records::Reference::new("company", id.to_string())
                        })
                        .collect::<Vec<_>>()
                };
                self.records
                    .resolve(db, scope, &references)
                    .await?
                    .into_iter()
                    .filter_map(|record| {
                        Some(bilibi_records::Hit {
                            kind: "company".into(),
                            id: record.id,
                            label: record.label?,
                            path: record.path,
                        })
                    })
                    .collect()
            } else {
                Vec::new()
            }
        } else {
            let own = self.id.map(|id| id.to_string());
            let mut hits = self
                .records
                .search(db, scope, &["company"], &self.parent_query)
                .await?;
            hits.retain(|hit| hit.kind == "company" && Some(&hit.id) != own.as_ref());
            hits
        };
        Ok(())
    }
    pub(super) fn parent_picker(&self) -> views::ParentPicker<'_> {
        views::ParentPicker {
            query: &self.parent_query,
            hits: self.records.picker_hits(&self.parent_hits),
            chosen: self
                .parent_chosen
                .as_ref()
                .map(|(id, label)| (*id, label.as_str())),
            changing: self.parent_changing,
        }
    }
    /// The record page saves a new parent (or none) through the same owner
    /// path as every inline fact, at the company's current version.
    pub(super) async fn save_parent(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &'static str,
        parent: Option<i64>,
    ) -> Result<()> {
        let id = self.id.ok_or(Error::Invalid)?;
        let version = self.current_version(db, scope).await?;
        let call = Call {
            scope,
            credential,
            service: "core/company.pages",
            event,
            contract: "core.company.company.change_parent",
        };
        let input = serde_json::json!({
            "company_id": id,
            "version": version,
            "parent_id": parent,
        });
        let status = match self.contracts.submit(db, &call, input).await {
            Ok(_) => CommitStatus::Saved,
            Err(bilibi_agent_api::Error::Backend(Error::Unauthorized)) => {
                return Err(Error::Unauthorized);
            }
            Err(bilibi_agent_api::Error::Forbidden) => CommitStatus::Error(
                "You may not set that parent, or this company is archived.".into(),
            ),
            Err(bilibi_agent_api::Error::Backend(Error::Conflict | Error::Stale { .. })) => {
                CommitStatus::Error(bilibi_ui::stale_record().into())
            }
            Err(bilibi_agent_api::Error::InvalidInput(errors)) => {
                Self::refusal_from_errors("Parent company", "", errors)
            }
            Err(_) => CommitStatus::failure(),
        };
        self.close_parent_picker();
        self.set_status("parent_id", status);
        Ok(())
    }
    /// The record page's company at its current version: a picker's pick or
    /// clear saves at once, so it starts from what is stored now.
    pub(super) async fn current_version(&self, db: &Db, scope: &Scope) -> Result<i64> {
        let id = self.id.ok_or(Error::Invalid)?;
        let client = db.get().await?;
        Ok(client
            .query_one(
                "SELECT version FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
                &[&scope.tenant(), &id],
            )
            .await?
            .get(0))
    }
    /// The tenant's active custom field `key`, if it is one.
    pub(super) async fn custom_definition(
        &self,
        db: &Db,
        scope: &Scope,
        key: &str,
    ) -> Result<Option<bilibi_custom_fields::Definition>> {
        let client = db.get().await?;
        Ok(crate::field_contributions::custom_fields()?
            .active(
                &**client,
                scope,
                crate::field_contributions::CUSTOM_RECORD_TYPE,
            )
            .await?
            .into_iter()
            .find(|definition| definition.key == key))
    }
    pub(super) async fn read_reference_queries(
        &mut self,
        db: &Db,
        scope: &Scope,
        value: &Value,
    ) -> Result<()> {
        let definitions = {
            let client = db.get().await?;
            crate::field_contributions::custom_fields()?
                .active(
                    &**client,
                    scope,
                    crate::field_contributions::CUSTOM_RECORD_TYPE,
                )
                .await?
        };
        for definition in definitions
            .iter()
            .filter(|definition| definition.kind == bilibi_custom_fields::Kind::Reference)
        {
            let name = format!("cf_{}", definition.key);
            let Some(query) = value
                .get(format!("custom_reference_search[{name}]"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let query: String = query.chars().take(100).collect();
            self.custom_pickers.queries.insert(name.to_owned(), query);
        }
        Ok(())
    }
    /// A record field's hit was chosen: the record page saves it at once
    /// through the update contract; the create form keeps it for the write.
    pub(super) async fn pick_reference(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        name: &str,
        raised: &str,
    ) -> Result<()> {
        let key = name.strip_prefix("cf_").ok_or(Error::Invalid)?;
        let definition = self
            .custom_definition(db, scope, key)
            .await?
            .filter(|definition| definition.kind == bilibi_custom_fields::Kind::Reference)
            .ok_or(Error::Invalid)?;
        let id = bilibi_custom_fields::picked(&definition, raised).ok_or(Error::Invalid)?;
        self.custom_pickers.queries.remove(name);
        self.custom_pickers.hits.remove(name);
        if self.operation == "detail" {
            let version = self.current_version(db, scope).await?;
            return self
                .save_custom(
                    db,
                    scope,
                    credential,
                    name,
                    &definition.label,
                    &id,
                    serde_json::json!({"key": key, "value": id}),
                    version,
                )
                .await;
        }
        let target = definition.target.as_deref().ok_or(Error::Internal)?;
        match self
            .records
            .resolve(db, scope, &[bilibi_records::Reference::new(target, id)])
            .await?
            .into_iter()
            .next()
        {
            Some(chosen) => {
                self.custom_pickers.chosen.insert(name.to_owned(), chosen);
            }
            None => {
                self.custom_pickers.chosen.remove(name);
                self.form.remove(name);
            }
        }
        self.errors.retain(|error| error.field != name);
        Ok(())
    }
    /// Saves one custom field pair through `core.company.update`, the same
    /// contract, capability, version check and audit as every custom fact.
    /// A refusal stays on the fact (`name`), never as a fatal error.
    pub(super) async fn save_custom(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        name: &str,
        label: &str,
        submitted: &str,
        pair: Value,
        version: i64,
    ) -> Result<()> {
        let id = self.id.ok_or(Error::Invalid)?;
        let input = serde_json::json!({
            "company_id": id,
            "version": version,
            "fields": {"custom": [pair]},
        });
        let result = self
            .contracts
            .submit(
                db,
                &Call {
                    scope,
                    credential,
                    service: "core/company.pages",
                    event: "save_custom_field",
                    contract: "core.company.update",
                },
                input,
            )
            .await;
        let status = self.field_commit_status(label, submitted, result)?;
        self.set_status(name, status);
        Ok(())
    }
    pub(super) fn query(&self) -> HashMap<String, String> {
        let mut values = self.params.to_params();
        values.extend(self.columns.params());
        if !self.field_filters.is_empty() {
            values.insert(
                "field_filters".into(),
                serde_json::to_string(&self.field_filters).unwrap_or_default(),
            );
        }
        values
    }

    pub(super) fn set_notice(&mut self, kind: StatusKind, message: impl Into<String>) {
        let message = message.into();
        if self.operation == "detail" {
            self.notice = Some((kind, message.clone()));
        }
        self.live_notice = Some((kind, message));
    }

    pub(super) fn set_edit_denied(&mut self) -> CommitStatus {
        let denied = bilibi_ui::forbidden("change this company");
        self.set_notice(StatusKind::Error, denied.clone());
        CommitStatus::Error(denied)
    }
}
