use super::*;
use bilibi_audit::console::{ConsoleResult, Outcome};
use bilibi_ui::{
    list_columns::{BuiltinColumn, ColumnsOutcome, ListColumns},
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest},
    params, SortDir,
};
use serde_json::Value;
use std::sync::LazyLock;

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_size_aliases: vec!["perPage".into()],
        omit_blank: vec!["search".into()],
        ..ListSpec::default()
    }
    .shared()
    .expect("query results spec")
});

#[derive(serde::Deserialize)]
pub(super) struct SavedDraft {
    pub id: i64,
    pub version: i64,
    pub draft: queries::QueryInput,
}

pub(super) struct Detail {
    pages: Pages,
    pub saved: Option<SavedDraft>,
    pub review_notice: String,
    awaiting_run: bool,
    pub draft: queries::QueryInput,
    pub parameters: queries::Parameters,
    pub detected: Vec<String>,
    pub list: ListState,
    pub result: Option<ConsoleResult>,
    pub columns: Option<ListColumns>,
    pub sort: Option<String>,
    pub descending: bool,
    pub error: String,
    pub success: String,
    /// What the page a redirect lands on shows.
    landing: Option<(StatusKind, String)>,
    pub pending: Option<DeleteTarget>,
    pub phrase_error: String,
    pub dirty: bool,
}
impl Detail {
    pub async fn load(
        db: &mut Db,
        pages: Pages,
        scope: &Scope,
        slug: &str,
        query: &HashMap<String, String>,
    ) -> Result<Self> {
        let record = if slug == "_new" {
            None
        } else {
            Some(
                pages
                    .queries
                    .get(db, scope, queries::QueryKey::Slug(slug))
                    .await
                    .map_err(database_error)?,
            )
        };
        let review = record.as_ref().and_then(queries::SavedQuery::ai_sql);
        let awaiting_run = review.is_some();
        let mut review_notice = String::new();
        if let Some((client, at)) = review {
            let client_db = db.get().await?;
            let locale = pages
                .locales
                .resolve(&**client_db, scope, None)
                .await?
                .locale;
            let display = pages
                .display
                .display(&**client_db, scope, None, locale)
                .await?;
            let stamp = jiff::Timestamp::try_from(at).map_err(|_| Error::Internal)?;
            let when = display.render(
                stamp,
                bilibi_datetime::Format::DateTime,
                bilibi_datetime::Precision::Minute,
            );
            let via = if client.is_empty() {
                "AI Connect".into()
            } else {
                format!("AI Connect ({client})")
            };
            review_notice = format!(
                "Saved by {} through {via} on {} (review SQL before running).",
                scope.user_name, when.text
            );
        }
        let saved = record.map(|record| SavedDraft {
            id: record.id,
            version: record.version,
            draft: record.input(),
        });
        let draft = saved
            .as_ref()
            .map(|saved| saved.draft.clone())
            .unwrap_or_else(|| queries::QueryInput {
                name: "Untitled query".into(),
                ..Default::default()
            });
        let detected = queries::extract_named_parameters(&draft.sql_query);
        let parameters = detected.iter().map(|key| (key.clone(), None)).collect();
        let mut state = Self {
            pages,
            saved,
            review_notice,
            awaiting_run,
            draft,
            detected,
            parameters,
            list: parse(query, SPEC.clone())?,
            result: None,
            columns: None,
            sort: None,
            descending: false,
            error: String::new(),
            success: String::new(),
            landing: None,
            pending: None,
            phrase_error: String::new(),
            dirty: false,
        };
        if !state.draft.sql_query.trim().is_empty() {
            state.run(db, scope).await?;
        }
        Ok(state)
    }
    async fn run(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        if self.awaiting_run {
            return Ok(());
        }
        self.error.clear();
        self.result = None;
        let options = queries::ConsoleOptions {
            parameters: self.parameters.clone(),
            order_by: self.sort.clone(),
            descending: self.descending,
        };
        let answer = self
            .pages
            .queries
            .execute(
                db,
                scope,
                queries::ConsoleRequest {
                    sql: &self.draft.sql_query,
                    name: Some(&self.draft.name),
                    page: self.list.page as i64,
                    per_page: self.list.page_size as i64,
                },
                &options,
                None,
            )
            .await;
        let answer = match answer {
            Ok(answer) => answer,
            Err(_) => {
                // If the recorder fails, C9 returns no answer. Keep the draft
                // visible instead of turning a recoverable run into a fatal mount.
                self.error = "The query could not be completed or audited. Your draft is still here; try again.".into();
                return Ok(());
            }
        };
        match answer.outcome {
            Outcome::Succeeded { .. } => {
                if let Some(result) = answer.result {
                    if self.list.clamp_to_last_page(result.last_page as u64, true) {
                        // C9 returns an empty out-of-bounds page; repeat against the
                        // clamped URL while retaining this page's unsaved draft.
                        return Box::pin(self.run(db, scope)).await;
                    }
                    let builtins = result
                        .columns
                        .iter()
                        .enumerate()
                        .map(|(i, label)| {
                            let column = BuiltinColumn::new(&format!("c{i}"), label);
                            // C9 resolves a name to its first position. A later
                            // duplicate cannot be independently sorted by name.
                            if result.columns[..i].contains(label) {
                                column
                            } else {
                                column.sortable(label)
                            }
                        })
                        .collect::<Vec<_>>();
                    if !builtins.is_empty() && builtins.len() <= 2048 {
                        if self
                            .columns
                            .as_ref()
                            .is_none_or(|state| state.builtins() != builtins)
                        {
                            self.columns = Some(
                                // no table: the columns are the query's own; the query decides what it reads
                                ListColumns::projection("query-results-table", builtins)
                                    .map_err(|_| Error::Internal)?,
                            );
                        }
                    } else {
                        self.columns = None;
                    }
                    self.result = Some(result);
                }
            }
            Outcome::Refused { message, .. } | Outcome::Failed { message } => self.error = message,
        }
        Ok(())
    }
    fn change(&mut self, value: &Value) -> Result<()> {
        let mut sql_changed = false;
        for (key, target, max) in [
            ("name", &mut self.draft.name, 600),
            ("description", &mut self.draft.description, 400_000),
            ("sql_query", &mut self.draft.sql_query, 400_000),
        ] {
            if let Some(value) = value.get(key) {
                let value = value.as_str().ok_or(Error::Invalid)?;
                if value.len() > max || value.contains('\0') {
                    return Err(Error::Invalid);
                }
                let value = queries::canonical_line_endings(value);
                if key == "sql_query" {
                    sql_changed = target.as_str() != value.as_ref();
                }
                *target = value.into_owned();
            }
        }
        self.detected = queries::extract_named_parameters(&self.draft.sql_query);
        self.parameters.retain(|key, _| self.detected.contains(key));
        for key in &self.detected {
            self.parameters.entry(key.clone()).or_insert(None);
        }
        self.dirty = self.saved.as_ref().is_none_or(|old| {
            old.draft.name != self.draft.name
                || old.draft.description != self.draft.description
                || old.draft.sql_query != self.draft.sql_query
        });
        // A new projection may no longer contain the selected result column.
        if sql_changed {
            self.sort = None;
            self.descending = false;
        }
        Ok(())
    }
    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
        editor: bool,
    ) -> Result<Option<String>> {
        let get = |key| value.get(key).and_then(Value::as_str);
        let kind = get("type").ok_or(Error::Invalid)?;
        if ["save", "duplicate", "request_delete", "delete"].contains(&kind) && !editor {
            self.error = bilibi_ui::forbidden("change saved queries");
            self.pending = None;
            return Ok(None);
        }
        match kind {
            "change_field" => self.change(value)?,
            "change_param" => {
                for (key, value) in params::form_values_checked(value, "parameters", 100_000)
                    .map_err(bilibi_database::Error::refused)?
                {
                    if self.detected.contains(&key) {
                        if value.len() > 100_000 {
                            return Err(Error::Invalid);
                        }
                        self.parameters
                            .insert(key, if value.is_empty() { None } else { Some(value) });
                    }
                }
            }
            "run_query" => {
                self.awaiting_run = false;
                self.list.page = 1;
                self.run(db, scope).await?;
            }
            "page_results" => {
                self.list.put_page(get("page"));
                self.run(db, scope).await?;
            }
            "result_page_size" => {
                self.list.apply_filters(
                    &params::form_values_checked(value, "filters", params::FIELD_LIMIT)
                        .map_err(bilibi_database::Error::refused)?,
                );
                self.run(db, scope).await?;
            }
            "results_grid" => {
                let column = if let Some(columns) = &mut self.columns {
                    match columns.handle(&values(value)) {
                        ColumnsOutcome::Sort(column) => Some(column),
                        _ => None,
                    }
                } else if get("op") == Some("sort") {
                    get("sort")
                        .and_then(|key| key.strip_prefix('c'))
                        .and_then(|index| index.parse::<usize>().ok())
                        .and_then(|index| self.result.as_ref()?.columns.get(index).cloned())
                } else {
                    None
                };
                if let Some(column) = column {
                    self.descending = self.sort.as_ref() == Some(&column) && !self.descending;
                    self.sort = Some(column);
                    self.list.page = 1;
                    self.run(db, scope).await?;
                }
            }
            "save" => {
                let mut input = serde_json::to_value(&self.draft).map_err(|_| Error::Internal)?;
                let rendered = get("query")
                    .map(|key| rendered_target(Some(key)))
                    .transpose()?;
                let current = self.saved.as_ref().map(|old| (old.id, old.version));
                if rendered != current {
                    self.error = write_message(Error::Conflict.into(), "save")?;
                    return Ok(None);
                }
                let operation = if let Some((id, version)) = rendered {
                    input["query_id"] = id.into();
                    input["version"] = version.into();
                    operations::UPDATE
                } else {
                    operations::CREATE
                };
                match self
                    .pages
                    .write(db, scope, credential, kind, operation, input)
                    .await
                {
                    Ok(result) => {
                        let redirect = if self.saved.is_none() {
                            Some(saved_path(&result)?)
                        } else {
                            None
                        };
                        let saved: SavedDraft =
                            serde_json::from_value(result).map_err(|_| Error::Internal)?;
                        if self.saved.as_ref().is_some_and(|previous| {
                            queries::canonical_line_endings(&previous.draft.sql_query)
                                != saved.draft.sql_query.as_str()
                        }) {
                            self.review_notice.clear();
                            self.awaiting_run = false;
                        }
                        self.draft = saved.draft.clone();
                        self.saved = Some(saved);
                        self.dirty = false;
                        self.error.clear();
                        self.success = "Query saved.".into();
                        if redirect.is_some() {
                            self.landing = Some((StatusKind::Success, self.success.clone()));
                        }
                        return Ok(redirect);
                    }
                    Err(error) => self.error = write_message(error, "save")?,
                }
            }
            "request_delete" if self.pending.is_some() => {}
            "request_delete" | "duplicate" => {
                let (id, version) = rendered_target(get("query"))?;
                if !self.saved.as_ref().is_some_and(|query| query.id == id) {
                    return Err(Error::Invalid);
                }
                if kind == "request_delete" {
                    self.phrase_error.clear();
                    match self
                        .pages
                        .review_delete(db, scope, credential, id, version)
                        .await
                    {
                        Ok(query) => self.pending = Some(query),
                        Err(error) => self.error = write_message(error, "review deletion of")?,
                    }
                } else {
                    match self
                        .pages
                        .write(
                            db,
                            scope,
                            credential,
                            kind,
                            operations::DUPLICATE,
                            target(id, version),
                        )
                        .await
                    {
                        Ok(result) => {
                            self.landing = Some((StatusKind::Success, "Query duplicated.".into()));
                            return Ok(Some(saved_path(&result)?));
                        }
                        Err(error) => self.error = write_message(error, "duplicate")?,
                    }
                }
            }
            "cancel_delete" => {
                self.pending = None;
                self.phrase_error.clear();
            }
            "delete" => {
                if let Some(query) = self
                    .pending
                    .take_if(|query| query.matches_confirmation(get("key")))
                {
                    let call_scope = scope
                        .clone()
                        .presenting_deletion_phrase(ConfirmPhrase::posted(value));
                    match self
                        .pages
                        .write(
                            db,
                            &call_scope,
                            credential,
                            kind,
                            operations::DELETE,
                            target(query.id, query.version),
                        )
                        .await
                    {
                        Ok(_) => {
                            self.landing = Some((
                                StatusKind::Success,
                                format!("Query “{}” was deleted.", query.name),
                            ));
                            return Ok(Some(ROOT.into()));
                        }
                        Err(AgentError::Backend(Error::Refused(line))) => {
                            self.phrase_error = line;
                            self.pending = Some(query);
                        }
                        Err(error) => self.error = write_message(error, "delete")?,
                    }
                }
            }
            "discard" if self.saved.is_none() => {
                self.landing = Some((StatusKind::Info, "Query discarded.".into()));
                return Ok(Some(ROOT.into()));
            }
            "clear-flash" => {
                self.success.clear();
                self.error.clear();
            }
            _ => return Err(Error::Invalid),
        }
        Ok(None)
    }
    pub fn sort_dir(&self) -> Option<SortDir> {
        self.sort.as_ref().map(|_| {
            if self.descending {
                SortDir::Desc
            } else {
                SortDir::Asc
            }
        })
    }
}
impl LiveState<Scope, Error> for Detail {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let editor = self.pages.editor(request.db, request.scope).await?;
            if !editor {
                self.pending = None;
            }
            let mut redirect = None;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(query) => {
                    self.list = parse(query, SPEC.clone())?;
                    self.run(request.db, request.scope).await?;
                }
                LiveInput::Event(value) => {
                    redirect = self
                        .event(request.db, request.scope, request.credential, value, editor)
                        .await?
                }
            }
            Ok(LiveBody {
                html: view::detail(self, editor)?,
                // Only a saved query has an address that can restore result navigation.
                query: if self.saved.is_some() {
                    self.list.to_params()
                } else {
                    HashMap::new()
                },
                flash: redirect.as_ref().and(self.landing.take()),
                redirect,
                rows: self.result.as_ref().map_or(0, |result| result.rows.len()),
                ..LiveBody::default()
            })
        })
    }
}
