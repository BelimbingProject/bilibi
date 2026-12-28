//! The Add document dialog: a child of the dialogs, which it shares `State`,
//! the pick-list options and the details form with.
use super::{details_form, select, NewDocument, Options, Related, State, UPLOAD};
use crate::web::{render, Pages};
use crate::{Source, LIST_CATEGORY, LIST_TYPE};
use bilibi_database::Db;
use bilibi_database::Result;
use bilibi_records::Resolved;
use bilibi_tenancy::Scope;
use bilibi_ui::{choices, page::Uploads, Button, Html, InputKind, Modal, ModalWidth};
use serde_json::{json, Value};

/// The document a quick add filed.
pub(crate) struct Added {
    pub id: i64,
    pub name: String,
    /// Other documents the reader may see that hold the same file.
    pub duplicates: usize,
}

/// A quick add: one form and one Save. The chosen file is received, kept and
/// filed in the same step, with the name taken from the file and the
/// category and type from the pick-lists' defaults, all changeable here. The
/// New document dialog offers a publish date, status and sub-category.
pub(crate) struct QuickDocument {
    state: State,
    related: Related,
    options: Options,
}
impl QuickDocument {
    /// Closing without adding removes the file the dialog stored.
    pub async fn discard(&mut self, db: &mut Db, pages: &Pages, scope: &Scope) {
        self.state.discard(db, pages, scope).await;
    }
    pub async fn new(
        db: &Db,
        pages: &Pages,
        scope: &Scope,
        fixed: Option<Resolved>,
    ) -> Result<Self> {
        let mut state = State::default();
        state.values.insert("source".into(), "internal".into());
        let client = db.get().await?;
        for (key, list) in [("category", LIST_CATEGORY), ("document_type", LIST_TYPE)] {
            if let Some(code) = pages.picklists.default(&**client, scope, list).await? {
                state.values.insert(key.into(), code);
            }
        }
        let options = Options {
            categories: pages.choices(db, scope, LIST_CATEGORY, None).await?,
            types: pages.choices(db, scope, LIST_TYPE, None).await?,
            ..Options::default()
        };
        Ok(Self {
            state,
            related: Related::new(fixed),
            options,
        })
    }
    fn source(&self) -> Source {
        Source::parse(self.state.value("source")).unwrap_or_default()
    }

    /// The dialog's own events; `false` for an event it does not own.
    pub async fn event(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        name: &str,
        value: &Value,
    ) -> Result<bool> {
        match name {
            "document_change" => {
                self.state.read(
                    value,
                    &[
                        "name",
                        "expires_on",
                        "source",
                        "external_url",
                        "category",
                        "document_type",
                    ],
                )?;
                self.related.search(db, pages, scope, value).await?;
            }
            "pick_related" | "clear_related" => {
                self.related.event(db, pages, scope, name, value).await?;
                self.state.errors.remove("related");
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// The create contract's input from what the dialog holds.
    fn input(&self) -> Value {
        let mut input = json!({"source": self.state.value("source")});
        for key in ["name", "expires_on", "category", "document_type"] {
            let value = self.state.value(key).trim();
            if !value.is_empty() {
                input[key] = json!(value);
            }
        }
        match self.source() {
            Source::Internal => {
                if let Some(stored) = &self.state.stored {
                    input["artifact_id"] = json!(stored.artifact_id);
                }
            }
            Source::External => input["external_url"] = json!(self.state.value("external_url")),
        }
        self.related.put(&mut input);
        input
    }

    /// More details: the New document dialog holding what this one holds,
    /// with a chosen file kept as Save would keep it.
    pub async fn expand(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        uploads: &mut Uploads,
        value: &Value,
    ) -> Result<NewDocument> {
        self.event(db, pages, scope, "document_change", value)
            .await?;
        self.state.notice.clear();
        let mut dialog = NewDocument::new(db, pages, scope, None).await?;
        if self.source() == Source::Internal {
            if let Some(file) = uploads.consume(UPLOAD).into_iter().next() {
                self.state.keep(db, pages, scope, file).await?;
            }
        }
        let state = std::mem::take(&mut self.state);
        dialog.related = std::mem::take(&mut self.related);
        dialog.state.values.extend(state.values);
        dialog.state.stored = state.stored;
        dialog.state.duplicates = state.duplicates;
        dialog.state.notice = state.notice;
        dialog.load_sub_categories(db, pages, scope).await?;
        Ok(dialog)
    }

    /// Receives the file, then files the document through
    /// `core.document.create`. `Some` once it is filed; a refusal stays in
    /// the dialog, with the file kept so Save can be pressed again.
    pub async fn submit(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        credential: &str,
        uploads: &mut Uploads,
        value: &Value,
    ) -> Result<Option<Added>> {
        if value["key"] == "change_file" {
            self.state.change_file(db, pages, scope, uploads).await;
            return Ok(None);
        }
        self.event(db, pages, scope, "document_change", value)
            .await?;
        self.state.submitted = true;
        self.state.errors.clear();
        self.state.notice.clear();
        if self.source() == Source::Internal {
            match uploads.consume(UPLOAD).into_iter().next() {
                Some(file) => self.state.keep(db, pages, scope, file).await?,
                None if self.state.stored.is_some() => {}
                None => {
                    self.state
                        .errors
                        .insert("file".into(), vec!["needs a file chosen first".into()]);
                }
            }
            if !self.state.errors.is_empty() || !self.state.notice.is_empty() {
                return Ok(None);
            }
        }
        let call = pages.call(scope, credential, "create", "core.document.create");
        match pages.contracts.submit(db, &call, self.input()).await {
            Ok(result) => Ok(Some(Added {
                id: result["result"]["id"]
                    .as_i64()
                    .ok_or(bilibi_database::Error::Internal)?,
                name: result["result"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                duplicates: self.state.duplicates.len(),
            })),
            Err(error) => {
                self.state
                    .refused(error, "The document was not added. Try again.")?;
                Ok(None)
            }
        }
    }

    pub fn render(
        &self,
        uploads: &Uploads,
        words: &bilibi_grid::RecordWords,
        prefix: &str,
        cancel_event: &str,
        framed: bool,
    ) -> Result<Html> {
        let state = &self.state;
        let mut details = render(select(
            state.field(words, "documents", prefix, "source", "Source"),
            choices(&[("A file", "internal"), ("A link", "external")]),
            "",
        ))?;
        match self.source() {
            Source::Internal => details.push(&state.file_control(prefix, uploads, true)?),
            Source::External => details.push(&render(
                state
                    .field(words, "documents", prefix, "external_url", "Link")
                    .kind(InputKind::Url)
                    .attr("maxlength", "2000")
                    .hint("An https:// address."),
            )?),
        }
        details.push(&state.filing_fields(words, prefix, self.source(), &self.related, framed)?);
        for field in [
            select(
                state.field(words, "documents", prefix, "category", "Category"),
                self.options.categories.clone(),
                "None",
            ),
            select(
                state.field(words, "documents", prefix, "document_type", "Type"),
                self.options.types.clone(),
                "None",
            ),
        ] {
            details.push(&render(field)?);
        }
        let mut body = state.feedback(words, words, prefix)?;
        body.push(&details_form(
            prefix,
            "quick_create",
            "Add document",
            cancel_event,
            details,
            render(Button {
                id: &format!("{prefix}-more"),
                button_type: "submit",
                name: "more",
                value: "1",
                working: "Opening…",
                body: Html::text("More details"),
                ..Button::default()
            })?,
        )?);
        render(Modal {
            id: &format!("{prefix}-modal"),
            title: "Add document",
            cancel_event,
            width: ModalWidth::Narrow,
            body,
            ..Modal::default()
        })
    }
}
