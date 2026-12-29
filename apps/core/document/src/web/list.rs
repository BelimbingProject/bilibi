//! `/documents`: the library the reader may see, with search, category,
//! type and status filters and `related=<kind>:<id>` in the address, the Add
//! document and New document dialogs, and Export CSV of the filtered metadata.
use super::{
    dialog::{self, NewDocument, QuickDocument},
    event, file_path, filter_of, no_desk_alert, no_desk_empty, path, related_of, reminder, render,
    BrowserZone, Clock, Pages, Region, INDEX,
};
use crate::{
    Document, Filter, Marks, Reference, Sort, Source, LIST_CATEGORY, LIST_STATUS, LIST_TYPE,
};
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_records::Resolved;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    download::FileBody,
    list_state::{InvalidPageSize, FILTERS_FORM},
    lists::RecordLink,
    page::*,
    params, ActionLink, BuiltinColumn, Button, ButtonVariant, Card, Choice, ColumnsOutcome,
    EmptyState, Filter as ListFilter, FilterToolbar, FlashGroup, FlexRow, FlexTable, Header, Html,
    IconButton, ListColumns, ListSpec, ListState, PageCounts, Pagination, Selection, SortDir,
    StatusKind, TableEmpty, ToolbarControl, NO_FLASH,
};
use jiff::{civil::Date, Timestamp};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, LazyLock},
    time::SystemTime,
};

mod actions;
use actions::{Deletion, Outcome, Previewing};

bilibi_table_columns::table_columns! { "core/document",
    static DOCUMENTS = bilibi_table_columns::TableColumns::new("core_documents")
        .references(&[
            ("expiry_activity_id", "core_activities"),
            ("expiry_user_id", "users"),
        ])
        .shown(&[
            ("document_type", "type"),
            ("expires_on", "expires"),
            ("last_revision_at", "last_revision"),
        ]);
}

const SIZES: [u64; 3] = [25, 50, 100];
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        sortable: BTreeMap::from([
            ("last_revision".into(), SortDir::Desc),
            ("name".into(), SortDir::Asc),
            ("publish_date".into(), SortDir::Desc),
            ("created".into(), SortDir::Desc),
        ]),
        default_sort: Some("last_revision".into()),
        page_sizes: SIZES.to_vec(),
        default_page_size: 25,
        page_size_param: "per_page".into(),
        invalid_page_size: InvalidPageSize::Default,
        filters: BTreeMap::from([
            ("category".into(), ListFilter::string("all")),
            ("type".into(), ListFilter::string("all")),
            ("status".into(), ListFilter::string("all")),
            ("show".into(), ListFilter::string("all")),
            ("expiry".into(), ListFilter::string("all")),
        ]),
        omit_blank: vec!["search".into()],
        ..ListSpec::default()
    }
    .shared()
    .expect("document list spec")
});

fn columns() -> Result<ListColumns> {
    // columns: DOCUMENTS
    ListColumns::mount(
        "documents",
        vec![
            BuiltinColumn::new("name", "Name")
                .grid_field("documents.name")
                .sortable("name"),
            BuiltinColumn::new("file", "Latest file").grid_field("document_revisions.file_name"),
            BuiltinColumn::new("category", "Category").grid_field("documents.category"),
            BuiltinColumn::new("type", "Type").grid_field("documents.document_type"),
            BuiltinColumn::new("status", "Status").grid_field("documents.status"),
            BuiltinColumn::new("marks", "Marks"),
            BuiltinColumn::new("expires", "Expires").grid_field("documents.expires_on"),
            BuiltinColumn::new("reminder", "Reminder"),
            BuiltinColumn::new("retention", "Retention ended"),
            BuiltinColumn::new("revision", "Revision").grid_field("documents.revision"),
            BuiltinColumn::new("publish_date", "Published")
                .grid_field("documents.publish_date")
                .sortable("publish_date"),
            BuiltinColumn::new("last_revision", "Last revision")
                .grid_field("documents.last_revision_at")
                .sortable("last_revision"),
        ],
    )
    .map_err(|_| Error::Internal)
}

/// A code's label from a list's choices; a retired code shows as itself.
fn label(options: &[Choice], code: Option<&str>) -> String {
    match code {
        None => String::new(),
        Some(code) => options
            .iter()
            .find(|c| c.value == code)
            .map_or_else(|| code.to_owned(), |c| c.label.clone()),
    }
}

/// A filter's choices: every value, then the list's.
fn with_all(label: &str, mut options: Vec<Choice>) -> Vec<Choice> {
    options.insert(0, Choice::new(label, "all"));
    options
}

struct RowState<'a> {
    marks: Marks,
    can_delete: bool,
    can_download: bool,
    can_preview: bool,
    retention_due_at: Option<SystemTime>,
    today: Date,
    reminder: Option<&'a crate::ExpiryReminder>,
}

enum Notice {
    Message(StatusKind, String),
    Added(String, String),
}

pub(crate) struct Index {
    pages: Pages,
    list: ListState,
    columns: KeptColumns,
    related: Option<Reference>,
    framed: bool,
    uploads: Uploads,
    dialog: Option<NewDocument>,
    quick: Option<QuickDocument>,
    flash: Option<Notice>,
    /// The ticked documents, which `Selection::apply` keeps: by id, or every
    /// match less those unticked since; cleared when the filters or sort
    /// change.
    selection: Selection,
    /// The keys of the rows on screen, which the page tick takes.
    page_keys: Vec<String>,
    confirm: Option<Deletion>,
    outcome: Option<Outcome>,
    preview: Option<Previewing>,
    /// Each list's choices, read once at mount.
    categories: Vec<Choice>,
    types: Vec<Choice>,
    statuses: Vec<Choice>,
    /// The browser's own zone, reported once per mount and on mode changes.
    browser_zone: BrowserZone,
}
impl Index {
    pub async fn new(
        db: &mut Db,
        pages: Pages,
        scope: &Scope,
        query: &HashMap<String, String>,
        framed: bool,
    ) -> Result<Self> {
        let categories = pages.choices(db, scope, LIST_CATEGORY, None).await?;
        let types = pages.choices(db, scope, LIST_TYPE, None).await?;
        let statuses = pages.choices(db, scope, LIST_STATUS, None).await?;
        let uploads = dialog::uploads(pages.documents.upload_limit(db, scope).await?);
        let columns =
            KeptColumns::later(pages.views.clone(), "core-document-list", columns()?, query);
        let mut index = Self {
            pages,
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            columns,
            related: related_of(query),
            framed,
            uploads,
            dialog: None,
            quick: None,
            flash: None,
            selection: Selection {
                event: "select".into(),
                noun: "documents".into(),
                ..Selection::default()
            },
            page_keys: Vec::new(),
            confirm: None,
            outcome: None,
            preview: None,
            categories,
            types,
            statuses,
            browser_zone: BrowserZone::new(),
        };
        index.reopen(db, scope, query).await?;
        Ok(index)
    }
    /// Opens the New document dialog the address names (`new=1`), so a
    /// remount after a dropped connection or a reload shows it again and a
    /// resumable upload in it carries on.
    async fn reopen(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        query: &HashMap<String, String>,
    ) -> Result<()> {
        if query.get("new").map(String::as_str) == Some("1")
            && self.dialog.is_none()
            && scope.current_company().is_some()
            && self.pages.documents.may_manage(db, scope).await?
        {
            let fixed = self.related_record(db, scope).await?;
            self.dialog = Some(NewDocument::new(db, &self.pages, scope, fixed).await?);
        }
        Ok(())
    }
    /// The filters in the address form `filter_of` reads.
    fn query(&self) -> HashMap<String, String> {
        let mut query = self.list.to_params();
        if let Some(related) = &self.related {
            query.insert("related".into(), format!("{}:{}", related.kind, related.id));
        }
        query
    }
    /// What the ticks belong to: the filters and the sort, not the page.
    fn fingerprint(&self) -> Vec<(String, String)> {
        let mut query: Vec<_> = self
            .query()
            .into_iter()
            .filter(|(key, _)| key != "page" && key != "per_page")
            .collect();
        query.sort();
        query
    }
    /// The record the list is filtered to, as the dialogs relate new documents
    /// to it, when the reader may see it.
    async fn related_record(&self, db: &mut Db, scope: &Scope) -> Result<Option<Resolved>> {
        match &self.related {
            Some(related) => Ok(self
                .pages
                .records
                .resolve(db, scope, std::slice::from_ref(related))
                .await?
                .into_iter()
                .next()),
            None => Ok(None),
        }
    }
    fn filter(&self) -> Filter {
        let mut query = self.query();
        query.insert("search".into(), self.list.search.clone());
        Filter {
            sort: match self.list.sort_by.as_deref() {
                Some("name") => Sort::Name,
                Some("publish_date") => Sort::PublishDate,
                Some("created") => Sort::Created,
                _ => Sort::LastRevision,
            },
            descending: self.list.sort_dir == Some(SortDir::Desc),
            page: self.list.page as i64,
            page_size: self.list.page_size as i64,
            ..filter_of(&query)
        }
    }

    async fn handle(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<Option<LiveBody>> {
        let name = event(value)?;
        if let Some(dialog) = &mut self.dialog {
            if dialog
                .event(db, &self.pages, scope, name, value, &mut self.uploads)
                .await?
            {
                return Ok(None);
            }
        }
        if let Some(quick) = &mut self.quick {
            if quick.event(db, &self.pages, scope, name, value).await? {
                return Ok(None);
            }
        }
        match name {
            "filters" => {
                let filters = params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.list.apply_filters(&filters);
            }
            "clear" => {
                self.related = None;
                self.list.apply_filters(&HashMap::from([
                    ("search".into(), String::new()),
                    ("category".into(), "all".into()),
                    ("type".into(), "all".into()),
                    ("status".into(), "all".into()),
                    ("show".into(), "all".into()),
                    ("expiry".into(), "all".into()),
                ]));
            }
            "page" => self
                .list
                .put_page(value.get("page").and_then(Value::as_str)),
            "sort" => {
                self.list.next_sort(value["sort"].as_str().unwrap_or(""));
            }
            "grid" => {
                let values = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                if let ColumnsOutcome::Sort(key) = self.columns.handle(db, scope, &values).await {
                    self.list.next_sort(&key);
                }
            }
            "close_modal" => {
                if let Some(mut dialog) = self.dialog.take() {
                    dialog.discard(db, &self.pages, scope).await;
                }
                self.uploads.clear(dialog::UPLOAD);
            }
            "quick" => {
                if !self.pages.documents.may_manage(db, scope).await? {
                    self.flash = Some(Notice::Message(
                        StatusKind::Error,
                        bilibi_ui::forbidden("create documents"),
                    ));
                } else if scope.current_company().is_none() {
                    self.flash = Some(Notice::Message(
                        StatusKind::Error,
                        crate::model::NO_DESK.into(),
                    ));
                } else {
                    let fixed = self.related_record(db, scope).await?;
                    self.uploads.clear(dialog::UPLOAD);
                    self.quick = Some(QuickDocument::new(db, &self.pages, scope, fixed).await?);
                }
            }
            "close_quick" => {
                if let Some(mut quick) = self.quick.take() {
                    quick.discard(db, &self.pages, scope).await;
                }
                self.uploads.clear(dialog::UPLOAD);
            }
            "quick_create" => {
                let pages = self.pages.shared();
                let Some(quick) = &mut self.quick else {
                    return Ok(None);
                };
                if value.get("more").is_some() {
                    let dialog = quick
                        .expand(db, &pages, scope, &mut self.uploads, value)
                        .await?;
                    self.quick = None;
                    self.dialog = Some(dialog);
                } else if let Some(added) = quick
                    .submit(db, &pages, scope, credential, &mut self.uploads, value)
                    .await?
                {
                    self.quick = None;
                    let message = match added.duplicates {
                        0 => format!("Added “{}”.", added.name),
                        1 => format!("Added “{}” (one other document has this file).", added.name),
                        n => format!(
                            "Added “{}” ({n} other documents have this file).",
                            added.name
                        ),
                    };
                    self.flash = Some(Notice::Added(message, path(added.id)));
                }
            }
            "select" => self.selection.apply(
                value["op"].as_str().unwrap_or(""),
                value["key"].as_str(),
                &self.page_keys,
            ),
            "request_delete" => self.request_delete(db, scope, value).await?,
            "cancel_delete" => self.confirm = None,
            "delete" => self.delete(db, scope, credential).await?,
            "close_result" => self.outcome = None,
            "preview" => self.open_preview(db, scope, value).await?,
            "close_preview" => self.preview = None,
            "create" => {
                let pages = self.pages.shared();
                let Some(dialog) = &mut self.dialog else {
                    return Ok(None);
                };
                if let Some(id) = dialog.submit(db, &pages, scope, credential, value).await? {
                    self.dialog = None;
                    return Ok(Some(LiveBody {
                        redirect: Some(path(id)),
                        flash: Some((StatusKind::Success, "Document created.".into())),
                        ..LiveBody::default()
                    }));
                }
            }
            "browser_timezone" => self.browser_zone.accept(value),
            "clear-flash" => self.flash = None,
            _ => return Err(Error::Invalid),
        }
        Ok(None)
    }

    fn row(
        &self,
        clock: &Clock,
        d: &Document,
        latest: Option<&crate::Revision>,
        state: RowState<'_>,
    ) -> Result<FlexRow> {
        let RowState {
            marks,
            can_delete,
            can_download,
            can_preview,
            retention_due_at,
            today,
            reminder,
        } = state;
        let id = d.id.to_string();
        let file = match (d.source, latest) {
            (Source::External, _) => match &d.external_url {
                Some(url) => render(ActionLink {
                    id: &format!("documents-{id}-link"),
                    href: url,
                    body: Html::text("Open link"),
                    ..ActionLink::default()
                })?,
                None => Html::text("—"),
            },
            (Source::Internal, Some(r)) if r.scan_status != crate::ScanStatus::Clean => {
                Html::text(&format!(
                    "{} ({})",
                    r.file_name.as_deref().unwrap_or("File"),
                    r.scan_status.label()
                ))
            }
            (Source::Internal, Some(r)) => match &r.file_name {
                Some(name) if can_download => render(ActionLink {
                    id: &format!("documents-{id}-file"),
                    href: &file_path(d.id, r.revision),
                    body: Html::text(name),
                    ..ActionLink::default()
                })?,
                Some(name) => Html::text(name),
                None => Html::text("—"),
            },
            _ => Html::text("—"),
        };
        let mut row = FlexRow::new(&id)
            .slot(
                "name",
                render(RecordLink {
                    workspace: self.framed,
                    kind: crate::MODULE,
                    record_id: &id,
                    href: &path(d.id),
                    class: "font-medium text-ink-strong hover:underline",
                    body: Html::text(&d.name),
                })?,
            )
            .slot("file", file)
            .slot(
                "category",
                Html::text(&label(&self.categories, d.category.as_deref())),
            )
            .slot(
                "type",
                Html::text(&label(&self.types, d.document_type.as_deref())),
            )
            .slot(
                "status",
                Html::text(&label(&self.statuses, Some(&d.status))),
            )
            .slot(
                "marks",
                Html::text(match (marks.favourite, marks.following) {
                    (true, true) => "Favourite · Following",
                    (true, false) => "Favourite",
                    (false, true) => "Following",
                    (false, false) => "",
                }),
            )
            .slot(
                "expires",
                Html::text(&match d.expires_on {
                    Some(on) if on < today => format!("{} (expired)", clock.date(on)),
                    Some(on) => clock.date(on),
                    None => String::new(),
                }),
            )
            .slot(
                "reminder",
                reminder::list_cell(
                    clock,
                    d.id,
                    reminder,
                    self.columns.mode() == bilibi_ui::flex_table::RowMode::Compact,
                )?,
            )
            .slot(
                "retention",
                match retention_due_at.and_then(|at| Timestamp::try_from(at).ok()) {
                    Some(at) => clock.html(&format!("documents-{id}-retention"), at)?,
                    None => Html::EMPTY,
                },
            )
            .slot("revision", Html::text(&d.revision.to_string()))
            .slot("publish_date", Html::text(&clock.date(d.publish_date)));
        row.cells.insert(
            "last_revision".into(),
            bilibi_ui::flex_table::Cell::instant(clock.instant(d.last_revision_at)),
        );
        row.dom_id = Some(format!("documents-{id}"));
        row.label = Some(d.name.clone());
        if can_preview {
            row.actions.push(&render(IconButton {
                id: &format!("documents-{id}-preview"),
                event: "preview",
                name: "id",
                value: &id,
                ..IconButton::new("eye", &format!("Preview {}", d.name))
            })?);
        }
        if can_delete {
            row.actions.push(&render(IconButton {
                id: &format!("documents-{id}-delete"),
                event: "request_delete",
                name: "id",
                value: &id,
                ..IconButton::delete(&format!("Delete {}", d.name))
            })?);
        }
        Ok(row)
    }

    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        self.columns.ready(db, scope).await?;
        let client = db.get().await?;
        let words = bilibi_grid::RecordWords::load(&**client, scope, "documents").await?;
        let revision_words =
            bilibi_grid::RecordWords::load(&**client, scope, "document_revisions").await?;

        let clock = self.pages.clock(db, scope).await?;
        let mut page = self.pages.documents.list(db, scope, &self.filter()).await?;
        let total_pages = (page.total.max(0) as u64).div_ceil(self.list.page_size);
        if self.list.clamp_to_last_page(total_pages, true) {
            page = self.pages.documents.list(db, scope, &self.filter()).await?;
        }
        let _ = self.columns.load(&page.entries, |d| d.id.to_string());
        let latest = self
            .pages
            .documents
            .latest_revisions(db, scope, &page.entries)
            .await?;
        let ids: Vec<i64> = page.entries.iter().map(|d| d.id).collect();
        let marks = self.pages.documents.marks(db, scope, &ids).await?;
        let reminders = self
            .pages
            .documents
            .reminders(db, scope, &page.entries)
            .await?;
        let may_manage = self.pages.documents.may_manage(db, scope).await?;
        let has_desk = scope.current_company().is_some();
        let can_manage_desks = if may_manage && !has_desk {
            self.pages.can_manage_desks(db, scope).await?
        } else {
            false
        };
        let changeable = if may_manage {
            self.pages
                .documents
                .granted(db, scope, &ids, "manage")
                .await?
        } else {
            HashSet::new()
        };
        let downloadable = if latest.is_empty() {
            HashSet::new()
        } else {
            self.pages
                .documents
                .granted(db, scope, &ids, "download")
                .await?
        };
        let mut today = HashMap::new();
        for d in &page.entries {
            if let std::collections::hash_map::Entry::Vacant(day) = today.entry(d.company_id) {
                day.insert(self.pages.filing_today(db, scope, d.company_id).await?);
            }
        }
        self.page_keys = ids.iter().map(i64::to_string).collect();
        let rows = page
            .entries
            .iter()
            .map(|d| {
                self.row(
                    &clock,
                    d,
                    latest.get(&d.id),
                    RowState {
                        marks: marks.get(&d.id).copied().unwrap_or_default(),
                        can_delete: changeable.contains(&d.id),
                        can_download: downloadable.contains(&d.id),
                        can_preview: downloadable.contains(&d.id)
                            && latest
                                .get(&d.id)
                                .filter(|r| r.scan_status == crate::ScanStatus::Clean)
                                .and_then(|r| r.content_type.as_deref())
                                .is_some_and(FileBody::previewable),
                        retention_due_at: page.retention_due_at.get(&d.id).copied(),
                        today: today[&d.company_id],
                        reminder: reminders.get(&d.id),
                    },
                )
            })
            .collect::<Result<Vec<_>>>()?;

        let export_tz = (clock.mode() == bilibi_datetime::Mode::Local)
            .then_some(self.browser_zone.zone.as_deref())
            .flatten();
        let mut actions = render(Button {
            id: "documents-export",
            href: &export_href(&self.query(), export_tz),
            body: Html::text("Export CSV"),
            ..Button::default()
        })?;
        if may_manage && has_desk {
            actions.push(&render(Button {
                id: "documents-quick",
                button_type: "button",
                event: "quick",
                variant: ButtonVariant::Primary,
                body: Html::text("Add document"),
                ..Button::default()
            })?);
        }
        let mut flash = NO_FLASH;
        let mut href = "";
        match &self.flash {
            Some(Notice::Added(message, path)) => {
                flash.success = message;
                href = path;
            }
            Some(Notice::Message(StatusKind::Success, message)) => flash.success = message,
            Some(Notice::Message(StatusKind::Info, message)) => flash.info = message,
            Some(Notice::Message(_, message)) => flash.error = message,
            None => {}
        }
        let mut body = render(
            FlashGroup {
                id: "documents-flash",
                flash,
            }
            .success_link(href),
        )?;
        let subtitle = if self
            .query()
            .get("show")
            .is_some_and(|v| v == "retention_due")
        {
            "Review private documents past every file’s retention window. All files have cleared their scans, and all legal holds and revision pins have been lifted."
        } else {
            match &self.related {
                Some(_) => "Linked to one record. Clear the filters to see every document.",
                None => "",
            }
        };
        let filtered = self.list.has_filters() || self.related.is_some();
        let empty_unfiltered = page.entries.is_empty() && !filtered;
        body.push(&render(Header {
            title: Html::text("Documents"),
            subtitle,
            actions,
            ..Header::default()
        })?);
        if may_manage && !has_desk && !empty_unfiltered {
            body.push(&no_desk_alert("documents-no-desk", can_manage_desks)?);
        }
        let form = self.list.filters_form();
        let mut show_choices = vec![
            Choice::new("All documents", "all"),
            Choice::new("My favourites", "favourites"),
            Choice::new("Documents I follow", "following"),
        ];
        if may_manage {
            show_choices.push(Choice::new("Retention due", "retention_due"));
        }
        body.push(&render(FilterToolbar::new(
            "documents-filters",
            vec![
                ToolbarControl::search(
                    "documents-search",
                    "search",
                    "Search documents",
                    &form["search"],
                    "Search by name...",
                ),
                ToolbarControl::select(
                    "documents-category",
                    "category",
                    "Category",
                    &form["category"],
                    with_all("All categories", self.categories.clone()),
                )
                .grid_field("documents.category"),
                ToolbarControl::select(
                    "documents-type",
                    "type",
                    "Type",
                    &form["type"],
                    with_all("All types", self.types.clone()),
                )
                .grid_field("documents.document_type"),
                ToolbarControl::select(
                    "documents-status",
                    "status",
                    "Status",
                    &form["status"],
                    with_all("All statuses", self.statuses.clone()),
                )
                .grid_field("documents.status"),
                ToolbarControl::select(
                    "documents-show",
                    "show",
                    "Show",
                    &form["show"],
                    show_choices,
                ),
                ToolbarControl::select(
                    "documents-expiry",
                    "expiry",
                    "Expiry",
                    &form["expiry"],
                    vec![
                        Choice::new("Any expiry", "all"),
                        Choice::new("Expired", "expired"),
                        Choice::new("Expiring in 30 days", "soon"),
                        Choice::new("Needs a reminder", "needs_reminder"),
                    ],
                )
                .grid_field("documents.expires_on"),
            ],
        ))?);
        let counts = PageCounts::new(
            self.list.page,
            self.list.page_size,
            page.total.max(0) as u64,
        );
        DOCUMENTS
            .load(
                db,
                scope,
                &mut self.columns,
                page.entries.iter().map(|document| document.id),
            )
            .await?;
        let mut table = FlexTable::new("documents", self.columns.flex_columns(), rows)
            .sorted(self.list.sort_by.as_deref(), self.list.sort_dir)
            .pagination(Pagination::new("documents-pagination", counts, &SIZES));
        if self
            .query()
            .get("expiry")
            .is_some_and(|value| value != "all")
        {
            table = table.phone_columns(&["name", "status", "expires", "reminder"]);
        }
        table.event = "grid";
        table.sort_event = "sort";
        self.columns.apply_to(&mut table);
        table.caption = "Documents";
        table.framed = false;
        // Ticks, the bar and a Delete on each row only for people who may
        // delete; a document they hold no manage grant on shows none.
        if may_manage {
            self.selection.matching = page.total.max(0) as u64;
            table.selection = Some(Selection {
                actions: render(Button {
                    id: "documents-delete-selected",
                    button_type: "button",
                    event: "request_delete",
                    variant: ButtonVariant::Danger,
                    body: Html::text("Delete…"),
                    ..Button::default()
                })?,
                ..self.selection.clone()
            });
        }
        table.actions = may_manage || !downloadable.is_empty();
        if page.entries.is_empty() {
            table.empty = Some(TableEmpty::State(if filtered {
                let clear = render(Button {
                    id: "documents-clear",
                    button_type: "button",
                    event: "clear",
                    body: Html::text("Clear filters"),
                    ..Button::default()
                })?;
                let (title, detail) = if self
                    .query()
                    .get("show")
                    .is_some_and(|v| v == "retention_due")
                {
                    (
                        "No documents due",
                        "A document appears here when every file has cleared its scan and passed its retention window, and all legal holds and revision pins have been lifted.",
                    )
                } else {
                    (
                        "No documents match",
                        "Clear the filters to see every document you may see.",
                    )
                };
                EmptyState::missing(title, detail).action(clear)
            } else if may_manage && !has_desk {
                no_desk_empty(can_manage_desks)?
            } else {
                let empty = EmptyState::missing(
                    "No documents yet",
                    "Add a document to keep its files and revisions in one place.",
                );
                if may_manage {
                    empty.action(render(Button {
                        id: "documents-quick-empty",
                        button_type: "button",
                        event: "quick",
                        variant: ButtonVariant::Primary,
                        body: Html::text("Add document"),
                        ..Button::default()
                    })?)
                } else {
                    empty
                }
            }));
        }
        body.push(&render(Card {
            id: "documents-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        if let Some(dialog) = &self.dialog {
            body.push(
                &dialog
                    .render(
                        db,
                        &self.pages,
                        scope,
                        &self.uploads,
                        (&words, &revision_words),
                        self.framed,
                    )
                    .await?,
            );
        }
        if let Some(quick) = &self.quick {
            body.push(&quick.render(
                &self.uploads,
                &words,
                "documents-quick",
                "close_quick",
                self.framed,
            )?);
        }
        body.push(&self.dialogs(&page.entries)?);
        let region = render(Region {
            id: "documents-region",
            target: false,
            timezone_request: Some(self.browser_zone.request()),
            body,
        })?;
        let html = render(bilibi_ui::Page {
            id: "documents-index",
            body: region,
            ..bilibi_ui::Page::default()
        })?
        .to_string();
        let mut query = self.query();
        if self.dialog.is_some() {
            query.insert("new".into(), "1".into());
        }
        Ok(LiveBody {
            html,
            query,
            rows: page.entries.len(),
            ..LiveBody::default()
        })
    }
}

fn export_href(query: &HashMap<String, String>, browser_zone: Option<&str>) -> String {
    let mut pairs: Vec<String> = [
        "search", "category", "type", "status", "show", "expiry", "related",
    ]
    .iter()
    .filter_map(|key| {
        query
            .get(*key)
            .filter(|v| !v.is_empty() && *v != "all")
            .map(|v| format!("{key}={}", encode(v)))
    })
    .collect();
    if let Some(zone) = browser_zone {
        pairs.push(format!("tz={}", encode(zone)));
    }
    pairs.sort();
    if pairs.is_empty() {
        format!("{INDEX}/export.csv")
    } else {
        format!("{INDEX}/export.csv?{}", pairs.join("&"))
    }
}
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~:".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

impl LiveState<Scope, Error> for Index {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let before = self.fingerprint();
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(query) => {
                    self.list =
                        ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?;
                    self.related = related_of(query);
                    self.columns.at_address(query);
                    self.reopen(request.db, request.scope, query).await?;
                }
                LiveInput::Event(value) => {
                    if let Some(body) = self
                        .handle(request.db, request.scope, request.credential, value)
                        .await?
                    {
                        return Ok(body);
                    }
                }
            }
            if self.fingerprint() != before {
                self.selection.clear();
            }
            self.view(request.db, request.scope).await
        })
    }
    fn uploads(&mut self) -> Option<&mut Uploads> {
        Some(&mut self.uploads)
    }
}
