//! New documents and revisions use the same file input as Add document.
//! Save waits for that input and stores its file before calling the contract.
use super::{refusal, render, store_refusal, Pages, Refusal};
use crate::{
    Reference, Revision, Source, StoredFile, Upload, FILE_TYPES, LIST_CATEGORY, LIST_STATUS,
    LIST_SUB_CATEGORY, LIST_TYPE, RECORD,
};
use askama::Template;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_records::{Hit, Resolved};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    choices, error_sentence, page::Uploads, params, upload::UploadSpec, ActionLink, Alert, Button,
    ButtonVariant, Choice, ErrorSummary, Field, Html, InputKind, Modal, ModalWidth, RecordPicker,
    StatusKind,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// The file input's name: the key a page consumes by.
pub const UPLOAD: &str = "file";
const FORM: &str = "document";
/// Long text fields post up to this many characters.
const LIMIT: usize = 10_000;

mod quick;
pub(crate) use quick::QuickDocument;

#[derive(Template)]
#[template(path = "documents_form.html")]
struct FormView<'a> {
    id: &'a str,
    change_event: &'a str,
    submit: &'a str,
    actions: Html,
    body: Html,
}

/// The uploads a page that offers the dialogs declares at mount, with the
/// tenant's upload limit (`Documents::upload_limit`) so a larger file is
/// refused before its bytes arrive. The file input is resumable: its chunks
/// wait on Media's staging disk, so a dropped connection or a reload carries
/// on from the bytes already there, up to Media's staging limit
/// (`docs/live-pages.md`, Resumable uploads).
pub fn uploads(limit: u64) -> Uploads {
    Uploads::new([UploadSpec::resumable(UPLOAD, limit).accept(
        FILE_TYPES
            .iter()
            .map(|(extension, _)| format!(".{extension}")),
    )])
}

/// The posted field each contract input path refuses.
fn field_of(path: &str) -> &str {
    match path.split('.').next().unwrap_or(path) {
        "artifact_id" | "file" => "file",
        "company" | "record" => "notice",
        other => other,
    }
}
fn label_of(field: &str) -> &'static str {
    match field {
        "name" => "Name",
        "publish_date" => "Publish date",
        "source" => "Source",
        "external_url" => "Link",
        "category" => "Category",
        "sub_category" => "Sub-category",
        "document_type" => "Type",
        "status" => "Status",
        "sync_id" => "Integration sync ID",
        "related_document_id" => "Related document",
        "related_revision_id" => "Related revision",
        "relation" => "Relation",
        "revision_label" | "label" => "Revision label",
        "replaces_revision_id" => "Replaces revision",
        "related" => "Related to",
        "file" => "File",
        "revision" => "Revision",
        "change_log" => "Change log",
        _ => "",
    }
}

/// What both dialogs share: the values, the stored file, the errors.
#[derive(Default)]
struct State {
    values: BTreeMap<String, String>,
    // The host gives each choice a fresh id, even for the same filename.
    // Keep its row until the contract succeeds, including across More details.
    stored: Option<(u64, StoredFile)>,
    selection_id: Option<u64>,
    named: bool,
    /// Documents the reader may see that already hold the stored file.
    duplicates: Vec<(i64, String)>,
    errors: BTreeMap<String, Vec<String>>,
    notice: String,
    submitted: bool,
}
impl State {
    fn value(&self, key: &str) -> &str {
        self.values.get(key).map_or("", String::as_str)
    }
    fn read(&mut self, value: &Value, keys: &[&str]) -> Result<()> {
        let form = params::form_values_checked(value, FORM, LIMIT).map_err(Error::refused)?;
        for key in keys {
            if let Some(v) = form.get(*key) {
                if *key == "name" {
                    self.named |= value["name_typed"].as_bool().unwrap_or(false);
                }
                self.values.insert((*key).into(), v.clone());
            }
        }
        if self.submitted {
            self.errors.clear();
        }
        Ok(())
    }
    /// Registration refreshes the dialog before any bytes arrive.
    fn selection(&mut self, uploads: &Uploads) {
        let entry = uploads.entries(UPLOAD).next();
        let id = entry.map(|e| e.id);
        if id != self.selection_id {
            self.selection_id = id;
            self.duplicates.clear();
            self.errors.remove("file");
            self.notice.clear();
        }
        if !self.named && self.value("source") == "internal" {
            let name = entry.filter(|e| e.valid()).map(|e| e.name.clone());
            self.values.insert("name".into(), name.unwrap_or_default());
        }
    }

    /// A contract retry may reuse its stored file only until the next choice.
    async fn receive(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        uploads: &Uploads,
    ) -> Result<bool> {
        self.selection(uploads);
        if self
            .stored
            .as_ref()
            .is_some_and(|(id, _)| Some(*id) != self.selection_id)
        {
            self.discard(db, pages, scope).await;
        }
        let Some(id) = self.selection_id else {
            self.errors
                .insert("file".into(), vec!["is required".into()]);
            return Ok(false);
        };
        let Some(file) = uploads
            .ready(UPLOAD)
            .into_iter()
            .next()
            .filter(|_| uploads.errors(UPLOAD).is_empty())
        else {
            // The file input shows progress or the specific refusal.
            return Ok(false);
        };
        if self.value("name").trim().is_empty() {
            self.values.insert("name".into(), file.name.to_owned());
        }
        if self.stored.is_some() {
            return Ok(true);
        }
        match pages
            .documents
            .store_file(
                db,
                scope,
                Upload {
                    bytes: file.bytes,
                    file_name: file.name,
                },
            )
            .await
        {
            Ok(stored) => {
                self.duplicates = pages
                    .documents
                    .duplicates_of_file(db, scope, &stored.sha256)
                    .await?
                    .into_iter()
                    .map(|d| (d.id, d.name))
                    .collect();
                self.stored = Some((id, stored));
            }
            Err(error) => {
                self.duplicates.clear();
                self.notice = store_refusal(error)?;
            }
        }
        Ok(self.stored.is_some())
    }
    /// Discards the file the dialog holds, when it is closed without filing.
    async fn discard(&mut self, db: &mut Db, pages: &Pages, scope: &Scope) {
        if let Some((_, stored)) = self.stored.take() {
            discard(db, pages, scope, stored).await;
        }
    }
    /// Keeps a refused contract call's reasons on their fields.
    fn refused(&mut self, error: bilibi_agent_api::Error, failed: &str) -> Result<()> {
        match refusal(error, failed)? {
            Refusal::Fields(fields) => {
                for (path, messages) in fields {
                    let field = field_of(&path);
                    if field == "notice" {
                        self.notice = messages.join(" ");
                    } else {
                        self.errors
                            .entry(field.to_owned())
                            .or_default()
                            .extend(messages);
                    }
                }
            }
            Refusal::Message(message) => self.notice = message,
        }
        Ok(())
    }
    fn sentences(&self, words: &bilibi_grid::RecordWords, key: &str) -> Vec<String> {
        self.errors
            .get(key)
            .map(|messages| {
                messages
                    .iter()
                    .map(|m| {
                        error_sentence(
                            words.field(
                                if key == "revision_label" {
                                    "label"
                                } else {
                                    key
                                },
                                label_of(key),
                            ),
                            m,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    fn field(
        &self,
        words: &bilibi_grid::RecordWords,
        table: &str,
        prefix: &str,
        key: &str,
        label: &str,
    ) -> Field {
        Field::in_form(FORM, key)
            .id(format!("{prefix}-{}", key.replace('_', "-")))
            .grid_field(format!(
                "{table}.{}",
                if key == "revision_label" {
                    "label"
                } else {
                    key
                }
            ))
            .label(words.field(
                if key == "revision_label" {
                    "label"
                } else {
                    key
                },
                label,
            ))
            .value(self.value(key))
            .errors(self.sentences(words, key))
            .attr("data-debounce", "300")
    }
    /// The summary of every error and the notice, above the fields.
    fn feedback(
        &self,
        words: &bilibi_grid::RecordWords,
        revision_words: &bilibi_grid::RecordWords,
        prefix: &str,
    ) -> Result<Html> {
        let mut body = Html::EMPTY;
        if self.submitted && !self.errors.is_empty() {
            let mut summary = ErrorSummary::new(format!("{prefix}-errors"));
            for (key, messages) in &self.errors {
                for message in messages {
                    summary.push(
                        format!("{prefix}-{}", key.replace('_', "-")),
                        error_sentence(
                            if key == "revision_label" {
                                revision_words.field("label", label_of(key))
                            } else {
                                words.field(key, label_of(key))
                            },
                            message,
                        ),
                    );
                }
            }
            body.push(&render(summary)?);
        }
        if !self.duplicates.is_empty() {
            let mut warning = Html::text("A document with this file already exists: ");
            for (index, (id, name)) in self.duplicates.iter().enumerate() {
                if index > 0 {
                    warning.push(&Html::text(", "));
                }
                warning.push(&render(ActionLink {
                    id: &format!("{prefix}-duplicate-{id}"),
                    href: &super::path(*id),
                    body: Html::text(name),
                    ..ActionLink::default()
                })?);
            }
            warning.push(&Html::text(". Save only if you want another."));
            body.push(&render(Alert {
                kind: StatusKind::Warning,
                id: &format!("{prefix}-duplicates"),
                body: warning,
                ..Alert::default()
            })?);
        }
        if !self.notice.is_empty() {
            body.push(&render(Alert {
                kind: StatusKind::Error,
                id: &format!("{prefix}-notice"),
                body: Html::text(&self.notice),
                ..Alert::default()
            })?);
        }
        Ok(body)
    }
    /// Render inside the form whose submit waits for the upload.
    fn upload(&self, prefix: &str, uploads: &Uploads) -> Result<Html> {
        let mut body = Html::EMPTY;
        body.push(&render(
            uploads
                .input(UPLOAD, format!("{prefix}-file"))
                .label("File"),
        )?);
        if let Some(errors) = self.errors.get("file") {
            body.push(&Html::text(
                &errors
                    .iter()
                    .map(|m| error_sentence("File", m))
                    .collect::<Vec<_>>()
                    .join(" "),
            ));
        }
        Ok(body)
    }
}

fn select(field: Field, options: Vec<Choice>, prompt: &str) -> Field {
    field
        .kind(InputKind::Select)
        .prompt(prompt)
        .options(options)
}

/// The pick-list choices a document's form offers.
#[derive(Default)]
struct Options {
    categories: Vec<Choice>,
    sub_categories: Vec<Choice>,
    types: Vec<Choice>,
    statuses: Vec<Choice>,
}

/// Removes a stored file the dialog let go of (replaced by another upload,
/// or the dialog closed) at once, rather than when its 24-hour discard job
/// runs (#699). That job stays the way out when this fails or the tab closes,
/// so a failure is only logged, by the file's token.
async fn discard(db: &mut Db, pages: &Pages, scope: &Scope, stored: StoredFile) {
    match pages
        .documents
        .discard_files(db, scope, std::slice::from_ref(&stored.artifact_id))
        .await
    {
        Ok(failed) => {
            for (token, error) in failed {
                bilibi_module_registry::server_log!(
                    Warning,
                    "warning: document dialog could not discard file {token}: {error:?}"
                );
            }
        }
        Err(error) => bilibi_module_registry::server_log!(
            Warning,
            "warning: document dialog could not discard a file: {error:?}"
        ),
    }
}

/// A new document, written in the dialog.
pub(crate) struct NewDocument {
    state: State,
    /// Set by a record panel: the record the document relates to.
    fixed: Option<Resolved>,
    related: Option<Resolved>,
    query: String,
    hits: Vec<Hit>,
    options: Options,
}
impl NewDocument {
    /// Closing without creating removes the file the dialog stored.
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
        if let Some(status) = pages
            .picklists
            .default(&**client, scope, LIST_STATUS)
            .await?
        {
            state.values.insert("status".into(), status);
        }
        let mut dialog = Self {
            state,
            fixed,
            related: None,
            query: String::new(),
            hits: Vec::new(),
            options: Options::default(),
        };
        dialog.options.categories = pages.choices(db, scope, LIST_CATEGORY, None).await?;
        dialog.options.types = pages.choices(db, scope, LIST_TYPE, None).await?;
        dialog.options.statuses = pages.choices(db, scope, LIST_STATUS, None).await?;
        Ok(dialog)
    }
    fn source(&self) -> Source {
        Source::parse(self.state.value("source")).unwrap_or_default()
    }

    fn related_document_id(&self) -> Option<i64> {
        self.state
            .value("related_document_id")
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0)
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
            "document_change" => self.read(db, pages, scope, value).await?,
            "pick_related" => {
                let (kind, id) = value["record"]
                    .as_str()
                    .and_then(|v| v.split_once(':'))
                    .ok_or(Error::Invalid)?;
                self.related = pages
                    .records
                    .resolve(db, scope, &[Reference::new(kind, id)])
                    .await?
                    .into_iter()
                    .next();
                self.state.errors.remove("related");
                self.hits.clear();
                self.query.clear();
            }
            "clear_related" => {
                self.related = None;
                self.hits.clear();
                self.query.clear();
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
    async fn read(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        value: &Value,
    ) -> Result<()> {
        let category = self.state.value("category").to_owned();
        self.state.read(
            value,
            &[
                "name",
                "publish_date",
                "source",
                "external_url",
                "category",
                "sub_category",
                "document_type",
                "status",
                "sync_id",
                "related_document_id",
                "lineage_document_id",
                "related_revision_id",
                "relation",
                "revision_label",
            ],
        )?;
        let target_cleared = self.state.value("related_document_id").trim().is_empty();
        let rendered_target = self.state.values.remove("lineage_document_id");
        if rendered_target.is_some_and(|target| {
            !target.is_empty()
                && (target_cleared || target.parse::<i64>().ok() != self.related_document_id())
        }) {
            self.state.values.remove("related_revision_id");
            if target_cleared
                && matches!(
                    self.state.value("relation").trim(),
                    "supersedes" | "replaces"
                )
            {
                self.state.values.remove("relation");
            }
        }
        // A new category clears the sub-category and offers its own.
        if self.state.value("category") != category {
            self.state.values.remove("sub_category");
            self.load_sub_categories(db, pages, scope).await?;
        }
        if self.fixed.is_none() {
            let form = params::form_values_checked(value, FORM, LIMIT).map_err(Error::refused)?;
            let query: String = form
                .get("related_search")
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
                    let kinds: Vec<&str> = pages
                        .records
                        .kinds()
                        .map(|kind| kind.key)
                        .filter(|key| *key != RECORD)
                        .take(bilibi_records::MAX_SEARCH_KINDS)
                        .collect();
                    pages.records.search(db, scope, &kinds, &self.query).await?
                };
            }
        }
        Ok(())
    }

    async fn load_sub_categories(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
    ) -> Result<()> {
        let category = self.state.value("category").to_owned();
        self.options.sub_categories = if category.is_empty() {
            Vec::new()
        } else {
            pages
                .choices(db, scope, LIST_SUB_CATEGORY, Some(&category))
                .await?
        };
        Ok(())
    }

    /// The create contract's input from what the dialog holds.
    fn input(&self) -> Value {
        let mut input = json!({"source": self.state.value("source")});
        let mut put = |key: &str| {
            let value = self.state.value(key).trim();
            if !value.is_empty() {
                input[key] = json!(value);
            }
        };
        for key in [
            "name",
            "publish_date",
            "category",
            "sub_category",
            "document_type",
            "status",
            "sync_id",
            "revision_label",
            "relation",
        ] {
            put(key);
        }
        for key in ["related_document_id", "related_revision_id"] {
            let value = self.state.value(key).trim();
            if !value.is_empty() {
                input[key] = value
                    .parse::<i64>()
                    .map_or_else(|_| json!(value), |id| json!(id));
            }
        }
        match self.source() {
            Source::Internal => {
                if let Some((_, stored)) = &self.state.stored {
                    input["artifact_id"] = json!(stored.artifact_id);
                }
            }
            Source::External => input["external_url"] = json!(self.state.value("external_url")),
        }
        if let Some(related) = self.fixed.as_ref().or(self.related.as_ref()) {
            input["related"] = json!([{"kind": related.reference.kind, "id": related.id}]);
        }
        input
    }

    /// Saves through `core.document.create`. `Some` is the new document's id.
    pub async fn submit(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        credential: &str,
        uploads: &mut Uploads,
        value: &Value,
    ) -> Result<Option<i64>> {
        self.read(db, pages, scope, value).await?;
        self.state.submitted = true;
        self.state.errors.clear();
        self.state.notice.clear();
        if self.source() == Source::Internal
            && !self.state.receive(db, pages, scope, uploads).await?
        {
            return Ok(None);
        }
        let call = pages.call(scope, credential, "create", "core.document.create");
        match pages.contracts.submit(db, &call, self.input()).await {
            Ok(result) => {
                uploads.clear(UPLOAD);
                if self.source() == Source::External {
                    self.state.discard(db, pages, scope).await;
                }
                Ok(result["result"]["id"].as_i64())
            }
            Err(error) => {
                self.state
                    .refused(error, "The document was not saved. Try again.")?;
                Ok(None)
            }
        }
    }

    pub async fn render(
        &mut self,
        db: &Db,
        pages: &Pages,
        scope: &Scope,
        uploads: &Uploads,
        words: (&bilibi_grid::RecordWords, &bilibi_grid::RecordWords),
        framed: bool,
    ) -> Result<Html> {
        let prefix = "documents-new";
        let cancel_event = "close_modal";
        let (words, revision_words) = words;
        self.state.selection(uploads);
        let state = &self.state;
        let related_document = self.related_document_id();
        let revision_options = match related_document {
            Some(id) => pages.related_revision_choices(db, scope, id).await?,
            None => None,
        };
        let lineage_document_id = related_document
            .map(|id| id.to_string())
            .unwrap_or_else(|| {
                if state.value("related_document_id").trim().is_empty() {
                    String::new()
                } else {
                    "invalid".into()
                }
            });
        let revision = state.field(
            words,
            "documents",
            prefix,
            "related_revision_id",
            "Related revision",
        );
        let revision = match revision_options {
            Some(options) => select(revision, options, "None"),
            None => select(revision, Vec::new(), "None")
                .disabled()
                .hint("Enter a related document you can view."),
        };
        let mut body = state.feedback(words, revision_words, prefix)?;
        let mut details = render(select(
            state.field(words, "documents", prefix, "source", "Source"),
            choices(&[("A file", "internal"), ("A link", "external")]),
            "",
        ))?;
        if self.source() == Source::Internal {
            details.push(&state.upload(prefix, uploads)?);
        } else {
            details.push(&render(
                state
                    .field(words, "documents", prefix, "external_url", "Link")
                    .kind(InputKind::Url)
                    .required()
                    .attr("maxlength", "2000")
                    .hint("An https:// address."),
            )?);
        }
        let mut fields = vec![
            state
                .field(words, "documents", prefix, "name", "Name")
                .attr("data-edited-marker", "name_typed")
                .attr("maxlength", "255")
                .hint(match self.source() {
                    Source::Internal => "",
                    Source::External => "Required for a link.",
                }),
            state
                .field(words, "documents", prefix, "publish_date", "Publish date")
                .kind(InputKind::Date)
                .hint("Today when left blank."),
            select(
                state.field(words, "documents", prefix, "category", "Category"),
                self.options.categories.clone(),
                "None",
            ),
        ];
        if !self.options.sub_categories.is_empty() {
            fields.push(select(
                state.field(words, "documents", prefix, "sub_category", "Sub-category"),
                self.options.sub_categories.clone(),
                "None",
            ));
        }
        fields.extend([
            select(
                state.field(words, "documents", prefix, "document_type", "Type"),
                self.options.types.clone(),
                "None",
            ),
            select(
                state.field(words, "documents", prefix, "status", "Status"),
                self.options.statuses.clone(),
                "",
            ),
            state
                .field(words, "documents", prefix, "sync_id", "Integration sync ID")
                .attr("maxlength", "255")
                .hint("Unique within this workspace when set."),
            state
                .field(
                    words,
                    "documents",
                    prefix,
                    "related_document_id",
                    "Related document ID",
                )
                .kind(InputKind::Number)
                .hint("Optional document you can view."),
            Field::in_form(FORM, "lineage_document_id")
                .id(format!("{prefix}-lineage-document-{lineage_document_id}"))
                .kind(InputKind::Hidden)
                .value(lineage_document_id),
            revision,
            select(
                state.field(words, "documents", prefix, "relation", "Relation"),
                choices(&[
                    ("None", ""),
                    ("Supersedes", "supersedes"),
                    ("Replaces", "replaces"),
                ]),
                "",
            ),
            state
                .field(
                    revision_words,
                    "document_revisions",
                    prefix,
                    "revision_label",
                    "First revision label",
                )
                .attr("maxlength", "100"),
        ]);
        for field in fields {
            details.push(&render(field)?);
        }
        match &self.fixed {
            Some(fixed) => {
                details.push(&Html::text("Related to "));
                details.push(&render(
                    fixed.pill(format!("{prefix}-related-pill"), framed),
                )?);
            }
            None => {
                let selected = self.related.as_ref().map(|r| {
                    (
                        format!("{}:{}", r.reference.kind, r.id),
                        r.pill(format!("{prefix}-related-pill"), framed),
                    )
                });
                details.push(&render(RecordPicker::new(
                    &format!("{prefix}-related"),
                    FORM,
                    "related",
                    "Related to",
                    &self.query,
                    &pages.records.picker_hits(&self.hits),
                    selected
                        .as_ref()
                        .map(|(value, pill)| (value.as_str(), pill.clone())),
                    ("pick_related", "clear_related"),
                    state.sentences(words, "related"),
                ))?);
            }
        }
        body.push(&details_form(
            prefix,
            "create",
            "Save document",
            cancel_event,
            details,
            Html::EMPTY,
        )?);
        render(Modal {
            id: &format!("{prefix}-modal"),
            title: "New document",
            cancel_event,
            width: ModalWidth::Wide,
            body,
            ..Modal::default()
        })
    }
}

/// The details form with Cancel and Save. `extra` follows Save, so Enter
/// still saves.
fn details_form(
    prefix: &str,
    submit: &str,
    save: &str,
    cancel_event: &str,
    body: Html,
    extra: Html,
) -> Result<Html> {
    let mut actions = render(Button {
        id: &format!("{prefix}-cancel"),
        button_type: "button",
        event: cancel_event,
        body: Html::text("Cancel"),
        ..Button::default()
    })?;
    actions.push(&render(Button {
        id: &format!("{prefix}-save"),
        button_type: "submit",
        variant: ButtonVariant::Primary,
        working: "Saving…",
        body: Html::text(save),
        ..Button::default()
    })?);
    actions.push(&extra);
    render(FormView {
        id: &format!("{prefix}-form"),
        change_event: "document_change",
        submit,
        actions,
        body,
    })
}

/// A new revision of one document, written in the dialog.
pub(crate) struct NewRevision {
    state: State,
    source: Source,
    latest: i32,
    prior: Vec<Choice>,
}
impl NewRevision {
    /// Closing without adding the revision removes the file it stored.
    pub async fn discard(&mut self, db: &mut Db, pages: &Pages, scope: &Scope) {
        self.state.discard(db, pages, scope).await;
    }
    pub fn new(source: Source, latest: i32, revisions: &[Revision]) -> Self {
        let mut state = State::default();
        state
            .values
            .insert("revision".into(), (latest.saturating_add(1)).to_string());
        Self {
            state,
            source,
            latest,
            prior: revisions
                .iter()
                .map(|r| {
                    Choice::new(
                        format!(
                            "{}{}",
                            r.revision,
                            r.label
                                .as_ref()
                                .map(|label| format!(" - {label}"))
                                .unwrap_or_default()
                        ),
                        r.id.to_string(),
                    )
                })
                .collect(),
        }
    }
    pub fn change(&mut self, value: &Value) -> Result<()> {
        self.state.read(
            value,
            &[
                "revision",
                "change_log",
                "external_url",
                "label",
                "replaces_revision_id",
            ],
        )
    }
    /// Saves through `core.document.add_revision`; `true` once saved.
    pub async fn submit(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        credential: &str,
        document: (i64, i64),
        uploads: &mut Uploads,
        value: &Value,
    ) -> Result<bool> {
        let (id, version) = document;
        self.change(value)?;
        self.state.submitted = true;
        self.state.errors.clear();
        self.state.notice.clear();
        let mut input =
            json!({"id": id, "version": version, "change_log": self.state.value("change_log")});
        match self.state.value("revision").trim().parse::<i64>() {
            Ok(number) if number > 0 => input["revision"] = json!(number),
            _ => {
                self.state
                    .errors
                    .insert("revision".into(), vec!["must be a whole number".into()]);
                return Ok(false);
            }
        }
        if !self.state.value("label").trim().is_empty() {
            input["label"] = json!(self.state.value("label"));
        }
        if !self.state.value("replaces_revision_id").trim().is_empty() {
            match self
                .state
                .value("replaces_revision_id")
                .trim()
                .parse::<i64>()
            {
                Ok(id) if id > 0 => input["replaces_revision_id"] = json!(id),
                _ => {
                    self.state.errors.insert(
                        "replaces_revision_id".into(),
                        vec!["needs an earlier revision".into()],
                    );
                    return Ok(false);
                }
            }
        }
        match self.source {
            Source::Internal => {
                if !self.state.receive(db, pages, scope, uploads).await? {
                    return Ok(false);
                }
                let (_, stored) = self.state.stored.as_ref().ok_or(Error::Internal)?;
                input["artifact_id"] = json!(stored.artifact_id);
            }
            Source::External => input["external_url"] = json!(self.state.value("external_url")),
        }
        let call = pages.call(
            scope,
            credential,
            "add_revision",
            "core.document.add_revision",
        );
        match pages.contracts.submit(db, &call, input).await {
            Ok(_) => {
                uploads.clear(UPLOAD);
                Ok(true)
            }
            Err(error) => {
                self.state
                    .refused(error, "The revision was not saved. Try again.")?;
                Ok(false)
            }
        }
    }
    pub fn render(
        &mut self,
        uploads: &Uploads,
        words: &bilibi_grid::RecordWords,
        prefix: &str,
        cancel_event: &str,
    ) -> Result<Html> {
        self.state.selection(uploads);
        let state = &self.state;
        let mut body = state.feedback(words, words, prefix)?;
        let mut details = Html::EMPTY;
        if self.source == Source::Internal {
            details.push(&state.upload(prefix, uploads)?);
        }
        if self.source == Source::External {
            details.push(&render(
                state
                    .field(words, "document_revisions", prefix, "external_url", "Link")
                    .kind(InputKind::Url)
                    .required()
                    .attr("maxlength", "2000")
                    .hint("The new https:// address."),
            )?);
        }
        details.push(&render(
            state
                .field(words, "document_revisions", prefix, "revision", "Revision")
                .kind(InputKind::Number)
                .attr("min", &(self.latest.saturating_add(1)).to_string())
                .hint(format!(
                    "Latest is {}, and a saved number never changes.",
                    self.latest
                )),
        )?);
        details.push(&render(
            state
                .field(
                    words,
                    "document_revisions",
                    prefix,
                    "label",
                    "Revision label",
                )
                .attr("maxlength", "100"),
        )?);
        let mut prior = vec![Choice::new("None", "")];
        prior.extend(self.prior.clone());
        details.push(&render(select(
            state.field(
                words,
                "document_revisions",
                prefix,
                "replaces_revision_id",
                "Replaces revision",
            ),
            prior,
            "",
        ))?);
        details.push(&render(
            state
                .field(
                    words,
                    "document_revisions",
                    prefix,
                    "change_log",
                    "Change log",
                )
                .kind(InputKind::Textarea)
                .required()
                .attr("rows", "3")
                .attr("maxlength", "2000"),
        )?);
        body.push(&details_form(
            prefix,
            "add_revision",
            "Save revision",
            cancel_event,
            details,
            Html::EMPTY,
        )?);
        render(Modal {
            id: &format!("{prefix}-modal"),
            title: "New revision",
            cancel_event,
            width: ModalWidth::Wide,
            body,
            ..Modal::default()
        })
    }
}
