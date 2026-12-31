use super::*;
use bilibi_grid::KeptColumns;
use bilibi_ui::{
    list_columns::{BuiltinColumn, ColumnsOutcome, ListColumns},
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest},
    params, SortDir,
};
use serde_json::Value;
use std::sync::LazyLock;

bilibi_table_columns::table_columns! { "core/user",
    static QUERIES = bilibi_table_columns::TableColumns::new("user_database_queries")
        .labels(&[
            ("slug", "Address name"),
            ("sql_query", "SQL query"),
            ("sql_saved_at", "SQL saved"),
            ("sql_saved_by", "SQL saved by"),
            ("sql_saved_client", "SQL saved from"),
            ("sql_saved_via_ai", "SQL saved by AI"),
        ])
        .references(&[("sql_saved_by", "users")])
        .exclude(&[("user_id", "Every row is the reader's own")]);
}

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        sortable: ["name", "description", "created_at", "updated_at"]
            .map(|key| {
                (
                    key.into(),
                    if key.ends_with("_at") {
                        SortDir::Desc
                    } else {
                        SortDir::Asc
                    },
                )
            })
            .into(),
        default_sort: Some("updated_at".into()),
        page_size_aliases: vec!["perPage".into()],
        omit_blank: vec!["search".into()],
        ..ListSpec::default()
    }
    .shared()
    .expect("database queries list spec")
});

pub(super) struct Index {
    pages: Pages,
    list: ListState,
    columns: KeptColumns,
    pending: Option<DeleteTarget>,
    phrase_error: String,
    success: String,
    /// What the page a redirect lands on shows.
    landing: Option<(StatusKind, String)>,
    error: String,
}
impl Index {
    pub fn new(pages: Pages, query: &HashMap<String, String>) -> Result<Self> {
        // columns: QUERIES
        let columns = KeptColumns::later(
            pages.views.clone(),
            "core-user-database-queries",
            ListColumns::mount(
                "database-queries-table",
                [
                    ("name", "Label"),
                    ("description", "Description"),
                    ("created_at", "Created"),
                    ("updated_at", "Updated"),
                ]
                .map(|(key, _label)| {
                    let mut column =
                        BuiltinColumn::new(key, super::fields::get(key).label).sortable(key);
                    if key.ends_with("_at") {
                        column.kind = bilibi_ui::flex_table::ColumnType::Datetime;
                    }
                    column
                })
                .to_vec(),
            )
            .map(|columns| columns.with_record_fields(super::fields::ALL.iter().copied()))
            .map_err(|_| Error::Internal)?,
            query,
        );
        Ok(Self {
            pages,
            list: parse(query, SPEC.clone())?,
            columns,
            pending: None,
            phrase_error: String::new(),
            success: String::new(),
            landing: None,
            error: String::new(),
        })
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
        if ["duplicate", "request_delete", "delete"].contains(&kind) && !editor {
            self.error = bilibi_ui::forbidden("change saved queries");
            self.pending = None;
            return Ok(None);
        }
        match kind {
            "filters" => self.list.apply_filters(
                &params::form_values_checked(value, "filters", params::FIELD_LIMIT)
                    .map_err(bilibi_database::Error::refused)?,
            ),
            "page" => self.list.put_page(get("page")),
            "sort" => {
                self.list.next_sort(get("sort").unwrap_or(""));
            }
            "grid" => {
                if let ColumnsOutcome::Sort(key) =
                    self.columns.handle(db, scope, &values(value)).await
                {
                    self.list.next_sort(&key);
                }
            }
            "clear-flash" => {
                self.error.clear();
                self.success.clear();
            }
            "request_delete" if self.pending.is_some() => {}
            "request_delete" | "duplicate" => {
                let (id, version) = rendered_target(get("query"))?;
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
                            self.phrase_error.clear();
                            self.success = format!("Query “{}” was deleted.", query.name);
                        }
                        Err(AgentError::Backend(Error::Refused(line))) => {
                            self.phrase_error = line;
                            self.pending = Some(query);
                        }
                        Err(error) => self.error = write_message(error, "delete")?,
                    }
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(None)
    }
}
impl LiveState<Scope, Error> for Index {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let editor = self.pages.editor(request.db, request.scope).await?;
            let mut redirect = None;
            match request.input {
                LiveInput::Params(query) => {
                    self.columns.at_address(query);
                    self.list = parse(query, SPEC.clone())?
                }
                LiveInput::Event(value) => {
                    redirect = self
                        .event(request.db, request.scope, request.credential, value, editor)
                        .await?
                }
                LiveInput::Refresh => {}
            }
            if !editor {
                self.pending = None;
            }
            if let Some((end, _)) = self.list.search.char_indices().nth(queries::SEARCH_LIMIT) {
                self.list.search.truncate(end);
            }
            let query = queries::ListQuery {
                search: self.list.search.clone(),
                page: self.list.page as i64,
                per_page: self.list.page_size as i64,
                sort: match self.list.sort_by.as_deref() {
                    Some("description") => queries::Sort::Description,
                    Some("created_at") => queries::Sort::CreatedAt,
                    Some("updated_at") => queries::Sort::UpdatedAt,
                    _ => queries::Sort::Name,
                },
                descending: self.list.sort_dir == Some(SortDir::Desc),
            };
            let mut found = self
                .pages
                .queries
                .list(request.db, request.scope, &query)
                .await
                .map_err(database_error)?;
            if self.list.clamp_to_last_page(found.last_page as u64, true) {
                found = self
                    .pages
                    .queries
                    .list(
                        request.db,
                        request.scope,
                        &queries::ListQuery {
                            page: self.list.page as i64,
                            ..query
                        },
                    )
                    .await
                    .map_err(database_error)?;
            }
            self.columns.ready(request.db, request.scope).await?;
            let ids = found.entries.iter().map(|query| query.id);
            QUERIES
                .load(request.db, request.scope, &mut self.columns, ids)
                .await?;
            let html = view::index(
                request.db,
                &self.pages,
                request.scope,
                &self.list,
                &self.columns,
                found,
                editor,
                self.pending.as_ref(),
                &self.phrase_error,
                &self.success,
                &self.error,
            )
            .await?;
            Ok(LiveBody {
                html,
                query: self.columns.query(self.list.to_params()),
                flash: redirect.as_ref().and(self.landing.take()),
                redirect,
                ..LiveBody::default()
            })
        })
    }
}
