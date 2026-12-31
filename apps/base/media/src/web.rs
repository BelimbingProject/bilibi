//! `/system/media/quarantine` (`base/media.pages`, operation `index`): the
//! tenant's stored files with what each malware scan decided, clean ones
//! included, with rescan and purge (issue 141). The list follows the Events
//! page.
//!
//! Rescan and purge are the `base.media.quarantine.*` contracts (ADR 01), as
//! agents call them. Purge confirms through the shared dialog: the request
//! holds the row's file id, and `purge` acts on that held request, never on a
//! client value. Media rechecks `admin.media.quarantine.manage` in its own
//! transaction; a refusal is a flash.
use crate::{agent, Media, QuarantinePage, QuarantineQuery, ScanState, QUARANTINE_MANAGE};
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_authz::effective_capabilities;
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, DisplayPolicy, Format, Precision};
use bilibi_grid::KeptColumns;
use bilibi_locale::{grouped, Locales};
use bilibi_module_registry::{
    contributions::{Access, Method, PageWrites, Pending, Route, PAGE_WRITES, ROUTES},
    Contribution, Provenance,
};
use bilibi_tenancy::{ReadClient, Scope};
use bilibi_ui::{
    list_state::{Filter, FILTERS_FORM},
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest,
    },
    params, Alert, Badge, BadgeKind, BuiltinColumn, Card, ColumnType, ColumnsOutcome,
    ConfirmDialog, ConfirmPhrase, FilterToolbar, FlashMap, FlexRow, FlexTable, Header, Html,
    IconButton, IconKind, Instant, ListColumns, ListSpec, ListState, PageCounts, Pagination,
    RowMode, StatusKind, Tab, TableEmpty, Tabs, ToolbarControl, NO_FLASH,
};
use jiff::Timestamp;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "base/media",
    static SCANNED = bilibi_table_columns::TableColumns::new("base_media_assets")
        .labels(&[
            ("mime_type", "File type"),
            ("file_size", "Size in bytes"),
            ("private", "Private"),
            ("parent_id", "Made from file"),
            ("created_by_id", "Uploaded by"),
            ("created_by_principal", "Stored by the system"),
            ("bytes_purged_at", "Contents removed"),
            ("purge_requested_at", "Removal asked"),
            ("scan_generation", "Times scanned"),
        ])
        .references(&[("created_by_id", "users")])
        .shown(&[
            ("original_filename", "file"),
            ("scan_state", "state"),
            ("scan_reason", "finding"),
            ("scan_signature", "finding"),
            ("created_at", "stored"),
            ("scanned_at", "scanned"),
        ])
        .exclude(&[
            ("disk", "Where the server keeps the bytes"),
            ("storage_key", "Where the server keeps the bytes"),
        ]);
}

pub const PATH: &str = "/system/media/quarantine";
pub(crate) const PAGES: &str = "base/media.pages";
const PAGE_SIZES: [u64; 3] = [25, 50, 100];
const STATES: [&str; 7] = [
    "attention",
    "infected",
    "failed",
    "pending",
    "unscanned",
    "clean",
    "all",
];

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        page_size_param: "per_page".into(),
        filters: BTreeMap::from([("state".into(), Filter::one_of(&STATES, "attention"))]),
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("quarantined file list spec")
});

fn builtins() -> Vec<BuiltinColumn> {
    let mut stored = BuiltinColumn::new("stored", "Stored");
    stored.kind = ColumnType::Datetime;
    let mut scanned = BuiltinColumn::new("scanned", "Scanned");
    scanned.kind = ColumnType::Datetime;
    vec![
        BuiltinColumn::new("file", "File"),
        BuiltinColumn::new("state", "Status"),
        BuiltinColumn::new("finding", "Finding"),
        BuiltinColumn::new("scanner", "Scanned by"),
        BuiltinColumn::new("record", "Attached to"),
        stored,
        scanned,
    ]
}

/// The module's page adapter; every field is shared by mounted states.
#[derive(Clone)]
pub(crate) struct Pages {
    /// Where each account's arrangement of a list is kept.
    pub views: std::sync::Arc<bilibi_grid::PageViews>,
    pub media: Arc<Media>,
    pub contracts: Arc<PageContracts>,
    pub display: Arc<DisplayPolicy>,
    pub locales: Arc<Locales>,
}

fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}
fn parse(query: &HashMap<String, String>) -> Result<ListState> {
    ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)
}

#[derive(Template)]
#[template(
    source = r#"<span class="block text-ink">{{ name }}</span>{% if let Some(detail) = detail %}<span class="block text-xs text-ink-muted">{{ detail }}</span>{% endif %}"#,
    ext = "html"
)]
struct TwoLines<'a> {
    name: &'a str,
    detail: Option<String>,
}

#[derive(Template)]
#[template(
    source = r#"{% import "flex_table.html" as flex %}{% call flex::instant(id=id, i=i) %}{% endcall %}"#,
    ext = "html"
)]
struct When<'a> {
    id: &'a str,
    i: Instant,
}

#[derive(Template)]
#[template(path = "media_quarantine.html")]
struct IndexView<'a> {
    flash: FlashMap<'a>,
    header: Html,
    parts: Vec<Html>,
    dialog: Html,
}

/// A purge the person asked for and has not yet confirmed.
struct Request {
    id: i64,
    name: String,
}

struct Index {
    pages: Pages,
    state: ListState,
    columns: KeptColumns,
    rows_changed: bool,
    /// The files last shown: a request names one of these.
    rows: Vec<crate::QuarantinedFile>,
    request: Option<Request>,
    phrase_error: String,
    flash: Option<(StatusKind, String)>,
}

fn reason(code: Option<&str>) -> Option<&'static str> {
    match code? {
        "too_large" => Some("Larger than the scanner accepts"),
        "scanner_unavailable" => Some("The scanner did not answer"),
        "file_unavailable" => Some("The stored file could not be read"),
        "scan_error" => Some("The check could not be recorded"),
        _ => None,
    }
}

impl Index {
    fn new(pages: Pages, query: &HashMap<String, String>) -> Result<Self> {
        let views = pages.views.clone();
        Ok(Self {
            pages,
            state: parse(query)?,
            // columns: SCANNED
            columns: KeptColumns::later(
                views.clone(),
                "base-media-scanned",
                ListColumns::mount("media-quarantine", builtins()).map_err(|_| Error::Internal)?,
                &Default::default(),
            ),
            rows_changed: true,
            rows: Vec::new(),
            request: None,
            phrase_error: String::new(),
            flash: None,
        })
    }
    fn flash(&mut self, kind: StatusKind, message: impl Into<String>) {
        self.flash = Some((kind, message.into()));
    }
    fn shown(&self, value: &Value) -> Option<&crate::QuarantinedFile> {
        let id = value
            .get("key")
            .and_then(Value::as_str)?
            .parse::<i64>()
            .ok()?;
        self.rows.iter().find(|row| row.id == id)
    }
    /// The page of files the list asks for. Search and paging run in SQL,
    /// so every matching file is within reach however many there are.
    async fn window(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        states: &[ScanState],
        search: &str,
    ) -> Result<QuarantinePage> {
        let query = QuarantineQuery {
            states,
            search,
            before: None,
            offset: i64::try_from(self.state.offset()).map_err(|_| Error::Invalid)?,
            limit: i64::try_from(self.state.page_size).map_err(|_| Error::Invalid)?,
        };
        self.pages
            .media
            .quarantine(client, scope, query)
            .await
            .map_err(|error| match error {
                crate::Error::Database(error) => error,
                _ => Error::Internal,
            })
    }
    /// One tab per status with how many files hold it; each is a link to this
    /// page filtered to that status, so a count is also the way in. A count
    /// is of the whole tenant, so its link drops the search.
    fn status_tabs(&self, current: &str, counts: &crate::ScanCounts, locale: &str) -> Result<Html> {
        let tabs = [
            (
                "attention",
                "Needs attention",
                counts.infected + counts.failed,
            ),
            ("infected", "Quarantined", counts.infected),
            ("failed", "Scan failed", counts.failed),
            ("pending", "Being checked", counts.pending),
            ("unscanned", "Not scanned", counts.unscanned),
            ("clean", "Clean", counts.clean),
            ("all", "All", counts.all),
        ];
        let links: Vec<(String, String, &str, String)> = tabs
            .iter()
            .map(|(value, label, count)| {
                let mut query = self.state.to_params();
                query.remove("page");
                query.remove("search");
                if *value == "attention" {
                    query.remove("state");
                } else {
                    query.insert("state".into(), (*value).into());
                }
                let shown = grouped(
                    locale,
                    u64::try_from((*count).min(crate::QUARANTINE_LIST_CAP)).unwrap_or(0),
                );
                let shown = if *count > crate::QUARANTINE_LIST_CAP {
                    format!("{shown}+")
                } else {
                    shown
                };
                (
                    format!("media-quarantine-tab-{value}"),
                    params::address(PATH, &query),
                    *label,
                    shown,
                )
            })
            .collect();
        render(Tabs {
            id: "media-quarantine-tabs",
            label: "Files by scan status",
            class: "",
            tabs: links
                .iter()
                .zip(tabs.iter())
                .map(|((id, href, label, count), (value, ..))| Tab {
                    id,
                    count: count.clone(),
                    ..Tab::patch(href, label, *value == current)
                })
                .collect(),
        })
    }
    fn counts(&self, found: &QuarantinePage) -> PageCounts {
        let total = u64::try_from(found.total).unwrap_or(0);
        PageCounts::new(self.state.page, self.state.page_size, total).or_more(found.more)
    }

    /// Run one quarantine contract as the page's person and say how it went.
    async fn act(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &'static str,
        id: i64,
        name: &str,
    ) -> Result<()> {
        let call = Call {
            scope,
            credential,
            service: PAGES,
            event,
            contract: if event == "rescan" {
                "base.media.quarantine.rescan"
            } else {
                "base.media.quarantine.purge"
            },
        };
        match self.pages.contracts.submit(db, &call, json!({"file_id": id})).await {
            Ok(_) if event == "rescan" => self.flash(
                StatusKind::Success,
                format!("{name} is being scanned again. It stays unavailable until the scanner calls it clean."),
            ),
            Ok(_) => self.flash(StatusKind::Success, format!("Deleting {name}.")),
            Err(ContractError::Backend(
                error @ (Error::StepUpRequired { .. } | Error::Unauthorized),
            )) => return Err(error),
            Err(ContractError::Backend(Error::Refused(message))) if event == "purge" => {
                self.phrase_error = message;
                self.request = Some(Request {
                    id,
                    name: name.to_owned(),
                });
            }
            Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                self.flash(StatusKind::Error, bilibi_ui::forbidden("manage quarantined files"))
            }
            Err(ContractError::InvalidInput(fields)) => {
                let reason = fields
                    .get("file_id")
                    .and_then(|messages| messages.first())
                    .cloned()
                    .unwrap_or_else(|| "The request was refused".into());
                self.flash(StatusKind::Error, format!("{name}: {reason}."))
            }
            Err(_) => self.flash(
                StatusKind::Error,
                "File storage is unavailable; nothing was changed.",
            ),
        }
        Ok(())
    }

    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        match get("type").ok_or(Error::Invalid)? {
            "filters" => self.state.apply_filters(
                &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ),
            "page" => self.state.put_page(get("page")),
            "grid" => match self
                .columns
                .handle(
                    db,
                    scope,
                    &params::string_values_checked(value, params::FIELD_LIMIT)
                        .map_err(Error::refused)?,
                )
                .await
            {
                ColumnsOutcome::Sort(_) => return Err(Error::Invalid),
                ColumnsOutcome::Update | ColumnsOutcome::Noop => self.rows_changed = false,
            },
            "clear-flash" => {
                if self
                    .flash
                    .as_ref()
                    .is_some_and(|(kind, _)| Some(kind.name()) == get("key"))
                {
                    self.flash = None;
                }
            }
            "rescan" => {
                // Gone since the list was drawn: the redraw shows that.
                if let Some(row) = self.shown(value) {
                    let (id, name) = (row.id, display_name(row).to_owned());
                    self.act(db, scope, credential, "rescan", id, &name).await?;
                }
            }
            "request_purge" => {
                if let Some(request) = self.shown(value).map(|row| Request {
                    id: row.id,
                    name: display_name(row).to_owned(),
                }) {
                    self.flash = None;
                    self.phrase_error.clear();
                    self.request = Some(request);
                }
            }
            "cancel_purge" => {
                self.request = None;
                self.phrase_error.clear();
            }
            "purge" => {
                if let Some(request) = self.request.take() {
                    let call_scope = scope
                        .clone()
                        .presenting_deletion_phrase(ConfirmPhrase::posted(value));
                    self.act(
                        db,
                        &call_scope,
                        credential,
                        "purge",
                        request.id,
                        &request.name,
                    )
                    .await?;
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.columns.ready(db, scope).await?;
        let pages = self.pages.clone();
        let client = db.get().await?;
        let locale = pages.locales.resolve(&**client, scope, None).await?.locale;
        let display = pages
            .display
            .display(&**client, scope, None, locale)
            .await?;
        let can_manage = effective_capabilities(&**client, scope)
            .await?
            .contains(QUARANTINE_MANAGE);
        let scanning = pages.media.scanning();
        let scan_counts = pages
            .media
            .scan_counts(&**client, scope)
            .await
            .map_err(|error| match error {
                crate::Error::Database(error) => error,
                _ => Error::Internal,
            })?;
        let filter = self.state.filters["state"].clone();
        let states = agent::states(&filter).ok_or(Error::Invalid)?;
        let search = self.state.search.trim().to_owned();
        let mut found = self.window(&**client, scope, &states, &search).await?;
        let mut counts = self.counts(&found);
        if self.state.clamp_to_last_page(counts.total_pages, true) {
            found = self.window(&**client, scope, &states, &search).await?;
            counts = self.counts(&found);
        }
        self.rows = found.files;
        if self.rows_changed {
            self.columns.load(&self.rows, |row| row.id.to_string());
        }
        let header = render(Header {
            title: Html::text("Malware scan"),
            ..Header::default()
        })?;
        let notice = if scanning {
            Html::EMPTY
        } else {
            render(Alert {
                kind: StatusKind::Info,
                id: "media-quarantine-no-scanner",
                class: "",
                body: Html::text(
                    "No malware scanner is installed. Uploaded files are not scanned.",
                ),
            })?
        };
        let form = self.state.filters_form();
        let toolbar = render(FilterToolbar::new(
            "media-quarantine-filters",
            vec![ToolbarControl::search(
                "media-quarantine-search",
                "search",
                "Search files",
                &form["search"],
                "Search by file name...",
            )],
        ))?;
        let tabs = self.status_tabs(&filter, &scan_counts, locale)?;
        let compact = self.columns.mode() == RowMode::Compact;
        let mut rows = Vec::with_capacity(self.rows.len());
        for file in &self.rows {
            let key = file.id.to_string();
            let requested = file.purge_requested_at.is_some();
            let purged = file.purged_at.is_some();
            let status = render(match (file.state, requested, purged) {
                (_, _, true) => Badge::status(BadgeKind::Neutral, "File deleted"),
                (_, true, _) => Badge::status(BadgeKind::Plain, "Deleting"),
                (ScanState::Infected, ..) => Badge::status(BadgeKind::Danger, "Quarantined"),
                (ScanState::Failed, ..) => Badge::status(BadgeKind::Warning, "Scan failed"),
                (ScanState::Pending, ..) => Badge::status(BadgeKind::Plain, "Being checked"),
                (ScanState::Unscanned, ..) => Badge::status(BadgeKind::Neutral, "Not scanned"),
                (ScanState::Clean, ..) => Badge::status(BadgeKind::Success, "Clean"),
            })?;
            let detail = (!compact).then(|| {
                let size = file.file_size.and_then(|bytes| u64::try_from(bytes).ok());
                [file.mime_type.clone(), size.map(bilibi_ui::file_size)]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" · ")
            });
            let scanner = match (&file.scanner, &file.scanner_version) {
                (Some(name), Some(version)) => Some(format!("{name} {version}")),
                (Some(name), None) => Some(name.clone()),
                _ => None,
            };
            let finding = match (&file.signature, reason(file.reason.as_deref())) {
                (Some(found), _) => Html::text(found),
                (None, Some(reason)) => Html::text(reason),
                (None, None) => Html::text("—"),
            };
            let scanned_by = match (scanner, file.state) {
                (Some(scanner), _) => Html::text(&scanner),
                (None, ScanState::Unscanned) => Html::text("Not scanned"),
                (None, _) => Html::text("—"),
            };
            let record = match &file.subject {
                Some((kind, id)) => Html::text(&format!("{kind} {id}")),
                None => Html::text("—"),
            };
            let stored_id = format!("media-quarantine-stored-{key}");
            let stored = render(When {
                id: &stored_id,
                i: instant(&display, file.created_at),
            })?;
            let scanned = match file.scanned_at {
                Some(at) => {
                    let id = format!("media-quarantine-scanned-{key}");
                    render(When {
                        id: &id,
                        i: instant(&display, at),
                    })?
                }
                None => Html::text("—"),
            };
            let mut actions = Html::EMPTY;
            if can_manage && scanning && !requested && file.state != ScanState::Clean {
                let id = format!("media-quarantine-rescan-{key}");
                actions.push(&render(IconButton {
                    id: &id,
                    kind: IconKind::Neutral,
                    event: "rescan",
                    data_role: "write",
                    name: "key",
                    value: &key,
                    ..IconButton::new("refresh", "Scan again")
                })?);
            }
            if can_manage
                && !purged
                && matches!(file.state, ScanState::Infected | ScanState::Failed)
            {
                let id = format!("media-quarantine-purge-{key}");
                actions.push(&render(IconButton {
                    id: &id,
                    event: "request_purge",
                    name: "key",
                    value: &key,
                    ..IconButton::delete("Delete file")
                })?);
            }
            let mut row = FlexRow::new(key.clone())
                .slot(
                    "file",
                    render(TwoLines {
                        name: display_name(file),
                        detail: detail.filter(|text| !text.is_empty()),
                    })?,
                )
                .slot("state", status)
                .slot("finding", finding)
                .slot("scanner", scanned_by)
                .slot("record", record)
                .slot("stored", stored)
                .slot("scanned", scanned);
            row.dom_id = Some(format!("media-quarantine-{key}"));
            row.actions = actions;
            rows.push(row);
        }
        let ids = self.rows.iter().map(|file| file.id);
        SCANNED.load(db, scope, &mut self.columns, ids).await?;
        let mut table =
            FlexTable::new("media-quarantine", self.columns.flex_columns(), rows).pagination(
                Pagination::new("media-quarantine-pagination", counts, &PAGE_SIZES),
            );
        self.columns.apply_to(&mut table);
        table.caption = "Scanned files";
        table.framed = false;
        table.actions = can_manage;
        if counts.total_entries == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(if search.is_empty() {
                "No files with this status."
            } else {
                "No files match this search."
            })));
        }
        let card = render(Card {
            id: "media-quarantine-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?;
        let dialog = match &self.request {
            Some(request) => {
                let consequence = format!("Delete “{}”?", request.name);
                ConfirmDialog {
                    id: "media-quarantine-purge-confirm",
                    consequence: &consequence,
                    detail: "The file is removed for good, while its scan record stays.",
                    confirm: "Delete file",
                    working: "Deleting…",
                    confirm_event: "purge",
                    cancel_event: "cancel_purge",
                }
                .typed(
                    &ConfirmPhrase::new(
                        "media-quarantine-purge-phrase",
                        bilibi_tenancy::deletion_phrase(&request.name),
                    )
                    .error(&self.phrase_error),
                )
                .map_err(|_| Error::Internal)?
            }
            None => Html::EMPTY,
        };
        let mut flash = NO_FLASH;
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => flash.success = message,
                StatusKind::Error => flash.error = message,
                StatusKind::Warning => flash.warning = message,
                StatusKind::Info => flash.info = message,
            }
        }
        IndexView {
            flash,
            header,
            parts: vec![notice, tabs, toolbar, card],
            dialog,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

fn display_name(file: &crate::QuarantinedFile) -> &str {
    crate::quarantine::display_filename(file.original_filename.as_deref())
}

fn instant(display: &DisplayContext, at: i64) -> Instant {
    let at = Timestamp::from_second(at).unwrap_or(Timestamp::UNIX_EPOCH);
    let rendered = display.render(at, Format::DateTime, Precision::Minute);
    Instant::new(
        &rendered.iso,
        &rendered.text,
        &rendered.company,
        &rendered.utc,
        rendered.mode.as_str(),
    )
}

impl LiveState<Scope, Error> for Index {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            self.rows_changed = true;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => self.state = parse(values)?,
                LiveInput::Event(value) => {
                    self.event(request.db, request.scope, request.credential, value)
                        .await?
                }
            }
            let html = self.render(request.db, request.scope).await?;
            Ok(LiveBody {
                html,
                query: self.state.to_params(),
                rows: self.rows.len(),
                ..LiveBody::default()
            })
        })
    }
}

impl Page<Scope, Error> for Pages {
    fn title(&self, operation: &str) -> Option<&'static str> {
        (operation == "index").then_some("Malware scan")
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            if request.operation != "index" {
                return Err(Error::NotFound);
            }
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut index = Index::new(self.clone(), request.query)?;
            let html = index.render(request.db, scope).await?;
            Ok(PageBody {
                html,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            if request.operation != "index" {
                return Ok(None);
            }
            let state: Box<dyn LiveState<Scope, Error>> =
                Box::new(Index::new(self.clone(), request.query)?);
            Ok(Some(state))
        })
    }
}

macro_rules! provenance {
    () => {
        Provenance {
            module: "base/media",
            source: file!(),
            line: line!(),
        }
    };
}
inventory::submit! { Contribution::new(ROUTES, "base/media.quarantine", provenance!(), &Route { company_scope: bilibi_module_registry::contributions::CompanyScope::Tenant,
    method: Method::Get, path: PATH, service: PAGES, operation: "index",
    access: Access::Capability(crate::QUARANTINE_VIEW), framed: true,
}) }
bilibi_menu::contribute!(
    "base/media",
    bilibi_menu::MenuItem::page("admin.system.media-quarantine", "Malware scan", PATH)
        .icon("shield-exclamation")
        .under("admin.security")
        .requires(bilibi_menu::Requirement::Capability(crate::QUARANTINE_VIEW))
        .order(40)
);
inventory::submit! { Contribution::new(PAGE_WRITES, PAGES, provenance!(), &PageWrites {
    service: PAGES,
    contracts: &[("rescan", "base.media.quarantine.rescan"), ("purge", "base.media.quarantine.purge")],
    pending: Pending::None,
}) }
