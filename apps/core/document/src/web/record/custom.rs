//! The tenant's custom fields on a document.
use super::*;

impl Detail {
    /// The tenant's active custom field with this control name (`cf_<key>`);
    /// `None` once it was archived while the page was open.
    async fn custom_definition(
        &self,
        db: &Db,
        scope: &Scope,
        name: &str,
    ) -> Result<Option<bilibi_custom_fields::Definition>> {
        let key = name.strip_prefix("cf_").ok_or(Error::Invalid)?;
        Ok(self
            .pages
            .documents
            .custom_fields(db, scope)
            .await?
            .into_iter()
            .find(|definition| definition.key == key))
    }

    /// Saves one custom field's `{key, value}` or `{key, values}` pair
    /// through `core.document.update`, as every other field.
    async fn submit_custom(
        &self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        version: i64,
        pair: Value,
    ) -> Result<std::result::Result<Value, Refusal>> {
        self.pages
            .submit(
                db,
                scope,
                credential,
                "save_custom_field",
                "core.document.update",
                json!({"id": self.id, "version": version, "patch": {"custom": [pair]}}),
                "The change was not saved. Try again.",
            )
            .await
    }

    /// One custom field's in-place save: a patch of that key alone. A
    /// several-choices field sends its ticked codes joined by commas.
    pub(super) async fn save_custom_field(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let field = value["field"].as_str().ok_or(Error::Invalid)?;
        if value["id"].as_str() != Some(&self.id.to_string()) {
            return Err(Error::Invalid);
        }
        let definition = self.custom_definition(db, scope, field).await?;
        let submitted = value["value"].as_str().ok_or(Error::Invalid)?;
        let version = value["version"]
            .as_str()
            .and_then(|v| v.parse::<i64>().ok())
            .ok_or(Error::Invalid)?;
        let key = field.strip_prefix("cf_").ok_or(Error::Invalid)?;
        let kind = definition.as_ref().map(|definition| definition.kind);
        let label = definition
            .as_ref()
            .map_or("Field", |definition| definition.label.as_str());
        let pair = match kind {
            // An archived field: the contract refuses its key.
            None => json!({"key": key, "value": submitted}),
            Some(bilibi_custom_fields::Kind::Choices) => {
                let codes = match bilibi_custom_fields::codes_value([submitted]) {
                    Value::Array(codes) => codes,
                    _ => Vec::new(),
                };
                json!({"key": key, "values": codes})
            }
            // A record field saves from its picker (`pick_custom_reference`).
            Some(bilibi_custom_fields::Kind::Reference) => return Err(Error::Invalid),
            Some(
                bilibi_custom_fields::Kind::Text
                | bilibi_custom_fields::Kind::Number
                | bilibi_custom_fields::Kind::Date
                | bilibi_custom_fields::Kind::Choice
                | bilibi_custom_fields::Kind::Boolean
                | bilibi_custom_fields::Kind::LongText
                | bilibi_custom_fields::Kind::Link
                | bilibi_custom_fields::Kind::Phone
                | bilibi_custom_fields::Kind::Email,
            ) => json!({"key": key, "value": submitted}),
        };
        let status = match self
            .submit_custom(db, scope, credential, version, pair)
            .await?
        {
            Ok(_) => CommitStatus::Saved,
            Err(Refusal::Fields(fields)) => {
                let reasons: Vec<&str> = fields.values().flatten().map(String::as_str).collect();
                CommitStatus::refusal(label, submitted, &reasons)
            }
            Err(Refusal::Message(message)) => CommitStatus::Error(message),
        };
        self.statuses.put(field, status);
        Ok(())
    }

    /// A record custom field's picker: `record` (`kind:id`) when picked,
    /// `None` when cleared. Saves at once with the document's version; a
    /// refusal shows under the picker.
    pub(super) async fn save_custom_reference(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        key: &str,
        record: Option<&str>,
    ) -> Result<()> {
        let name = crate::custom::name(key);
        let Some(definition) = self.custom_definition(db, scope, &name).await? else {
            // Archived while the page was open: the next render drops it.
            return Ok(());
        };
        if definition.kind != bilibi_custom_fields::Kind::Reference {
            return Err(Error::Invalid);
        }
        let value = match record {
            Some(record) => {
                json!(bilibi_custom_fields::picked(&definition, record).ok_or(Error::Invalid)?)
            }
            None => Value::Null,
        };
        let version = self.pages.documents.get(db, scope, self.id).await?.version;
        let pair = json!({"key": definition.key, "value": value});
        let status = match self
            .submit_custom(db, scope, credential, version, pair)
            .await?
        {
            Ok(_) => {
                self.references.remove(&name);
                CommitStatus::Saved
            }
            Err(refusal) => CommitStatus::Error(bilibi_ui::error_sentence(
                &definition.label,
                &refusal.text(),
            )),
        };
        self.statuses.put(name, status);
        Ok(())
    }

    /// A record custom field's picker search: the form posts
    /// `custom_reference[cf_<key>_search]`.
    pub(super) async fn search_custom_reference(
        &mut self,
        db: &Db,
        scope: &Scope,
        value: &Value,
    ) -> Result<()> {
        let form = params::form_values_checked(value, REFERENCE_FORM, params::FIELD_LIMIT)
            .map_err(Error::refused)?;
        let Some((name, query)) = form
            .iter()
            .find_map(|(field, text)| Some((field.strip_suffix("_search")?, text)))
        else {
            return Err(Error::Invalid);
        };
        let Some(definition) = self.custom_definition(db, scope, name).await? else {
            return Ok(());
        };
        if definition.kind != bilibi_custom_fields::Kind::Reference {
            return Err(Error::Invalid);
        }
        let query: String = query.chars().take(100).collect();
        self.references.insert(name.to_owned(), query);
        Ok(())
    }

    pub(super) async fn search(&mut self, db: &mut Db, scope: &Scope, value: &Value) -> Result<()> {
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
                let kinds: Vec<&str> = self
                    .pages
                    .records
                    .kinds()
                    .map(|kind| kind.key)
                    .take(bilibi_records::MAX_SEARCH_KINDS)
                    .collect();
                self.pages
                    .records
                    .search(db, scope, &kinds, &self.query)
                    .await?
            };
        }
        Ok(())
    }

    /// The tenant's custom fields as facts that edit in place: title, key
    /// and value.
    pub(super) async fn custom_rows(
        &self,
        db: &mut Db,
        scope: &Scope,
        d: &Document,
        editable: bool,
    ) -> Result<Vec<(String, String, Html)>> {
        use bilibi_custom_fields::Kind;
        let definitions = self.pages.documents.custom_fields(db, scope).await?;
        // Every record field's held record, named in one read with the
        // reader's own access.
        let held: Vec<(&str, Reference)> = definitions
            .iter()
            .filter(|definition| definition.kind == Kind::Reference)
            .filter_map(|definition| {
                let target = definition.target.as_deref()?;
                let id = d.custom.get(&definition.key)?.as_str()?;
                Some((definition.key.as_str(), Reference::new(target, id)))
            })
            .collect();
        let references: Vec<Reference> = held.iter().map(|(_, r)| r.clone()).collect();
        let named: HashMap<&str, bilibi_records::Resolved> = held
            .iter()
            .map(|(key, _)| *key)
            .zip(self.pages.records.resolve(db, scope, &references).await?)
            .collect();
        let values = self.pages.documents.custom_values();
        let mut rows = Vec::new();
        for definition in &definitions {
            let name = crate::custom::name(&definition.key);
            let stored = d.custom.get(&definition.key);
            let parent = definition
                .parent_field
                .as_deref()
                .and_then(|key| d.custom.get(key))
                .and_then(Value::as_str);
            let codes = bilibi_custom_fields::codes_of(stored);
            let value = match definition.kind {
                Kind::Choices => codes.join(","),
                _ => stored
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            };
            let mut field = InlineField::new(
                format!("document-{}", name.replace('_', "-")),
                name.clone(),
                format!("Edit {}", definition.label),
                value.clone(),
            )
            .version(d.version)
            .allow_empty()
            .status(self.statuses.get(&name));
            field.save_event = "save_custom_field".into();
            field.id_value = d.id.to_string();
            if !editable {
                field = field.readonly();
            }
            if let Some(help) = &definition.help {
                field.hint = help.clone();
            }
            let html = match (definition.kind, definition.picklist.as_deref()) {
                (Kind::Choices, Some(_)) => {
                    let client = db.get().await?;
                    let shown = values
                        .choice_text(&**client, scope, definition, stored)
                        .await?;
                    let editor = bilibi_ui::MultiSelect::new(format!("{name}-input"), &name)
                        .label(&definition.label)
                        .in_fact()
                        .options(
                            values
                                .choice_options(&**client, scope, definition, &codes, parent)
                                .await?,
                        )
                        .values(codes.iter().map(|code| (*code).to_owned()).collect())
                        .wrapper_class("mb-0");
                    render(InlineChoice {
                        field,
                        display: Html::text(if shown.is_empty() { "—" } else { &shown }),
                        editor: render(editor)?,
                    })?
                }
                (Kind::Reference, _) => {
                    self.custom_reference(
                        db,
                        scope,
                        definition,
                        &name,
                        named.get(definition.key.as_str()),
                        editable,
                    )
                    .await?
                }
                (Kind::Choice, Some(_)) => {
                    let client = db.get().await?;
                    let shown = values
                        .choice_text(&**client, scope, definition, stored)
                        .await?;
                    let editor = bilibi_ui::Combobox::new(format!("{name}-input"), &name)
                        .value(&value)
                        .options(
                            values
                                .choice_options(&**client, scope, definition, &[&value], parent)
                                .await?,
                        )
                        .wrapper_class("mb-0");
                    render(InlineChoice {
                        field,
                        display: Html::text(if shown.is_empty() { "—" } else { &shown }),
                        editor: render(editor)?,
                    })?
                }
                (Kind::LongText, _) => render(bilibi_ui::InlineLongText { field, rows: 5 })?,
                (Kind::Boolean, _) => {
                    let editor = bilibi_ui::Field::named(&name)
                        .id(format!("{name}-input"))
                        .label(&definition.label)
                        .value(&value)
                        .kind(bilibi_ui::InputKind::Switch);
                    render(InlineChoice {
                        field,
                        display: Html::text(match value.as_str() {
                            "true" => "Yes",
                            "false" => "No",
                            _ => "—",
                        }),
                        editor: render(editor)?,
                    })?
                }
                (Kind::Email, _) => render(InlineEdit {
                    field: field.input_type("email"),
                })?,
                (Kind::Phone, _) => render(InlineEdit {
                    field: field.input_type("tel"),
                })?,
                (Kind::Link, _) => render(InlineEdit {
                    field: field.input_type("url"),
                })?,
                (Kind::Date, _) => {
                    field = field.input_type("date");
                    render(InlineEdit { field })?
                }
                // A pick-list field always names its list; without one it
                // reads and edits as its stored text.
                (Kind::Text | Kind::Number | Kind::Choice | Kind::Choices, _) => {
                    render(InlineEdit { field })?
                }
            };
            rows.push((
                definition.label.clone(),
                format!("custom-{}", definition.key),
                html,
            ));
        }
        Ok(rows)
    }

    /// A record custom field: its pill, and for an editor the picker that
    /// saves a pick at once (`pick_custom_reference`) or clears it (`clear_custom_reference`,
    /// the picker's Remove). A refusal shows under the picker.
    async fn custom_reference(
        &self,
        db: &mut Db,
        scope: &Scope,
        definition: &bilibi_custom_fields::Definition,
        name: &str,
        held: Option<&bilibi_records::Resolved>,
        editable: bool,
    ) -> Result<Html> {
        let dom = format!("document-{}", name.replace('_', "-"));
        let pill = held.map(|resolved| resolved.pill(format!("{dom}-pill"), self.framed));
        if !editable {
            return match pill {
                Some(pill) => render(pill),
                None => Ok(Html::text("—")),
            };
        }
        let errors = match self.statuses.get(name) {
            CommitStatus::Error(message) => vec![message],
            _ => Vec::new(),
        };
        let query = self.references.get(name).map_or("", String::as_str);
        let hits = if query.trim().is_empty() {
            Vec::new()
        } else {
            self.pages
                .documents
                .custom_values()
                .reference_hits(db, scope, definition, query)
                .await?
        };
        let selected = held
            .zip(pill)
            .map(|(resolved, pill)| (format!("{}:{}", resolved.reference.kind, resolved.id), pill));
        let picker = render(
            RecordPicker::new(
                &dom,
                REFERENCE_FORM,
                name,
                &definition.label,
                query,
                &hits,
                selected
                    .as_ref()
                    .map(|(value, pill)| (value.as_str(), pill.clone())),
                (PICK_CUSTOM, CLEAR_CUSTOM),
                errors,
            )
            .key(&definition.key)
            // Clearing saves at once on the record page.
            .in_fact(),
        )?;
        let mut form = render(Form {
            id: &format!("{dom}-form"),
            event: "custom_reference_change",
            change: true,
            body: picker,
            ..Form::default()
        })?;
        form.push(&render(CommitOutcome::saved(
            format!("{dom}-status"),
            self.statuses.get(name),
        ))?);
        Ok(form)
    }
}
