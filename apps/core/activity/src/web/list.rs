//! `/activities`: every activity the reader may see, with search, kind,
//! open or closed, and "mine" filters in the address, and the New call, New
//! task and New note dialog. The same list shows as a table, as a
//! calendar (`display=calendar`, base/ui `Calendar`) or as the tasks in
//! tiles by status (`display=board`, base/ui `Board`): the search and
//! "whose" filters apply to all, and dragging on the calendar or a tile
//! calls the same change contract.
use super::{
    event, form::Dialog, icon, refusal, render, sentences, series_delete, status_badge, urgency,
    BrowserZone, Clock, Pages, Refusal, Region, DONE_FAILED, DONE_FORBIDDEN,
};
use crate::{Activity, Filter, Mine, Reference, Shape, Sort, State};
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    board::{self, BoardMove, BoardState},
    calendar::{
        self, Calendar, CalendarItem, CalendarLane, CalendarMove, CalendarSlot, CalendarState,
        CalendarWhen,
    },
    choices,
    list_state::{InvalidPageSize, FILTERS_FORM},
    lists::RecordLink,
    page::*,
    params, BuiltinColumn, Button, ButtonVariant, Card, ColumnsOutcome, ConfirmDialog, EmptyState,
    Filter as ListFilter, FilterToolbar, FlashGroup, FlexRow, FlexTable, Header, Html, Icon,
    IconButton, ListColumns, ListSpec, ListState, PageCounts, Pagination, SortDir, StatusKind, Tab,
    TableEmpty, Tabs, ToolbarControl, NO_FLASH,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

mod series;
mod tiles;
mod year;
use tiles::{board_columns, slot_times, Slot};

bilibi_table_columns::table_columns! { "core/activity",
    static ACTIVITIES = bilibi_table_columns::TableColumns::new("core_activities")
        .shown(&[
            ("subject", "title"),
            ("related_id", "related"),
            ("related_kind", "related"),
            ("assignee_user_id", "assignee"),
        ]);
}

const SIZES: [u64; 3] = [25, 50, 100];
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        sortable: BTreeMap::from([
            ("when".into(), SortDir::Asc),
            ("title".into(), SortDir::Asc),
            ("status".into(), SortDir::Asc),
            ("created".into(), SortDir::Desc),
        ]),
        default_sort: Some("when".into()),
        page_sizes: SIZES.to_vec(),
        default_page_size: 25,
        page_size_param: "per_page".into(),
        invalid_page_size: InvalidPageSize::Default,
        filters: BTreeMap::from([
            (
                "kind".into(),
                ListFilter::one_of(&["all", "call", "meeting", "task", "note"], "all"),
            ),
            (
                "state".into(),
                ListFilter::one_of(&["open", "closed", "all"], "open"),
            ),
            (
                "mine".into(),
                ListFilter::one_of(&["any", "assignee", "guest", "todo"], "any"),
            ),
            ("tag".into(), ListFilter::string("")),
            ("exclude_tag".into(), ListFilter::string("")),
        ]),
        omit_blank: vec!["search".into()],
        ..ListSpec::default()
    }
    .shared()
    .expect("activity list spec")
});

fn columns() -> Result<ListColumns> {
    // columns: ACTIVITIES
    Ok(ListColumns::mount(
        "activities",
        vec![
            BuiltinColumn::new("title", "Subject")
                .grid_field("activities.subject")
                .sortable("title"),
            BuiltinColumn::new("kind", "Shape").grid_field("activities.kind"),
            BuiltinColumn::new("status", "Status")
                .grid_field("activities.status")
                .sortable("status"),
            BuiltinColumn::new("when", "When").sortable("when"),
            BuiltinColumn::new("related", "Related to").grid_field("activities.related_id"),
            BuiltinColumn::new("assignee", "Assigned to").grid_field("activities.assignee_user_id"),
        ],
    )
    .map_err(|_| Error::Internal)?
    .with_record_fields([bilibi_ui::RecordField {
        vocabulary: "activities.tags",
        ..bilibi_ui::RecordField::new("tags", "Tags", bilibi_ui::RecordFieldType::String)
    }]))
}

/// `series=<id>` narrows the list to one repeating series.
fn series(query: &HashMap<String, String>) -> Option<i64> {
    query
        .get("series")
        .and_then(|id| id.parse::<i64>().ok())
        .filter(|id| *id > 0)
}

/// How the list is shown: the address's `display`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Display {
    Table,
    Calendar,
    /// The tasks as tiles in a column for each status.
    Board,
}
impl Display {
    fn parse(query: &HashMap<String, String>) -> Self {
        match query.get("display").map(String::as_str) {
            Some("calendar") => Self::Calendar,
            Some("board") => Self::Board,
            _ => Self::Table,
        }
    }
}

/// The query keys the calendar and the status tiles keep in the address.
const CALENDAR_KEYS: [&str; 4] = ["view", "date", "lanes", "column"];
fn calendar_query(query: &HashMap<String, String>) -> HashMap<String, String> {
    query
        .iter()
        .filter(|(key, _)| CALENDAR_KEYS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.chars().take(200).collect()))
        .collect()
}

/// A kind's colour on the calendar (a `cat-*` data role, never a status).
/// A tag's `cat-*` data role: its code's place in the eight, so one tag keeps
/// one colour on every event.
fn tag_tone(code: &str) -> u8 {
    let hash = code.bytes().fold(0u32, |hash, byte| {
        hash.wrapping_mul(31).wrapping_add(u32::from(byte))
    });
    (hash % 8) as u8 + 1
}

fn tone(kind: Shape) -> u8 {
    match kind {
        Shape::Call => 1,
        Shape::Meeting => 2,
        Shape::Task => 3,
        Shape::Note => 4,
    }
}

/// `related=<kind>:<id>` narrows the list to one record's activities.
fn related(query: &HashMap<String, String>) -> Option<Reference> {
    let (kind, id) = query.get("related")?.split_once(':')?;
    (!kind.is_empty() && !id.is_empty() && kind.len() <= 100 && id.len() <= 64)
        .then(|| Reference::new(kind, id))
}

enum CalendarNotice {
    Error(String),
    Moved { title: String, at: jiff::Timestamp },
}

pub(crate) struct Index {
    pages: Pages,
    list: ListState,
    columns: ListColumns,
    related: Option<Reference>,
    series: Option<i64>,
    display: Display,
    /// The calendar's view, date and lanes (and the tiles' phone column)
    /// from the address.
    calendar_query: HashMap<String, String>,
    /// How far each status column of the tiles is shown, and the phone's
    /// column.
    board: BoardState,
    /// The tile whose Move dialog is open, and its errors.
    board_moving: Option<String>,
    board_errors: Vec<String>,
    board_notice: Option<(StatusKind, String)>,
    /// A free calendar slot waiting for its kind.
    slot: Option<Slot>,
    /// The repeating row whose Delete series dialog is open.
    series_delete: Option<series_delete::Open>,
    /// The calendar item whose Move dialog is open, and its errors.
    moving: Option<(String, String)>,
    move_errors: Vec<String>,
    /// The last calendar move's outcome, announced on the calendar.
    notice: Option<CalendarNotice>,
    framed: bool,
    zone: BrowserZone,
    dialog: Option<Dialog>,
    /// The activity Close asks about: its id, title and version.
    confirm: Option<(i64, String, i64)>,
    flash: Option<(StatusKind, String)>,
}
impl Index {
    pub fn new(pages: Pages, query: &HashMap<String, String>, framed: bool) -> Result<Self> {
        Ok(Self {
            pages,
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            columns: columns()?,
            related: related(query),
            series: series(query),
            display: Display::parse(query),
            calendar_query: calendar_query(query),
            board: BoardState::parse(query, &board_columns(&[])),
            board_moving: None,
            board_errors: Vec::new(),
            board_notice: None,
            slot: None,
            series_delete: None,
            moving: None,
            move_errors: Vec::new(),
            notice: None,
            framed,
            zone: BrowserZone::new(),
            dialog: None,
            confirm: None,
            flash: None,
        })
    }
    fn filter(&self) -> Filter {
        Filter {
            search: self.list.search.trim().chars().take(200).collect(),
            kind: Shape::parse(&self.list.filters["kind"]),
            state: match self.list.filters["state"].as_str() {
                "closed" => State::Closed,
                "all" => State::All,
                _ => State::Open,
            },
            mine: match self.list.filters["mine"].as_str() {
                "assignee" => Mine::Assignee,
                "guest" => Mine::Guest,
                "todo" => Mine::Todo,
                _ => Mine::Any,
            },
            tag: Some(self.list.filters["tag"].clone()).filter(|tag| !tag.is_empty()),
            exclude_tag: Some(self.list.filters["exclude_tag"].clone())
                .filter(|tag| !tag.is_empty()),
            related: self.related.clone(),
            between: None,
            series: self.series,
            sort: match self.list.sort_by.as_deref() {
                Some("title") => Sort::Title,
                Some("status") => Sort::Status,
                Some("created") => Sort::Created,
                _ => Sort::When,
            },
            descending: self.list.sort_dir == Some(SortDir::Desc),
            page: self.list.page as i64,
            page_size: self.list.page_size as i64,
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
                .event(db, &self.pages, scope, credential, name, value)
                .await?
            {
                return Ok(None);
            }
        }
        match name {
            "browser_timezone" => self.zone.accept(value),
            "filters" => {
                let filters = params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.list.apply_filters(&filters);
            }
            "display" => {
                self.display = match value["tab"].as_str() {
                    Some("calendar") => Display::Calendar,
                    Some("board") => Display::Board,
                    _ => Display::Table,
                };
                self.moving = None;
                self.move_errors.clear();
                self.board_moving = None;
                self.board_errors.clear();
                self.slot = None;
            }
            calendar::SLOT => {
                let clock = Clock::new(db, &self.pages, scope, self.zone.zone.as_deref()).await?;
                if !clock.ready {
                    self.notice = Some(CalendarNotice::Error(
                        "The browser time zone is not available yet. Try again.".into(),
                    ));
                } else if value["timezone"].as_str() != Some(clock.zone.as_str()) {
                    self.notice = Some(CalendarNotice::Error(
                        "The calendar time zone changed. Choose the slot again.".into(),
                    ));
                } else if !self.pages.activities.may_create(db, scope).await? {
                    self.notice = Some(CalendarNotice::Error(
                        "You do not have permission to create activities.".into(),
                    ));
                } else if !super::has_filing_company(scope) {
                    self.notice = Some(CalendarNotice::Error(super::NO_DESK.into()));
                } else {
                    match CalendarSlot::from_event(value, &clock.zone) {
                        Ok(slot) => {
                            let (start, end) = slot_times(&slot, &clock);
                            let assignee = self.slot_assignee(db, scope, &slot).await?;
                            self.slot = Some(Slot::new(clock, start, end, assignee));
                            self.notice = None;
                        }
                        Err(sentence) => self.notice = Some(CalendarNotice::Error(sentence)),
                    }
                }
            }
            "cancel_slot" => self.slot = None,
            "slot_save" => {
                let form = params::form_values_checked(value, "slot", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let Some(mut slot) = self.slot.take() else {
                    return Ok(None);
                };
                slot.read(&form)?;
                // The browser marks an Ends the person edited.
                if value.get("ends_typed").is_some() {
                    slot.follows = None;
                }
                if !self.pages.activities.may_create(db, scope).await? {
                    self.notice = Some(CalendarNotice::Error(
                        "You do not have permission to create activities.".into(),
                    ));
                    return Ok(None);
                }
                if !super::has_filing_company(scope) {
                    self.notice = Some(CalendarNotice::Error(super::NO_DESK.into()));
                    return Ok(None);
                }
                if !slot.errors.is_empty() {
                    self.slot = Some(slot);
                    return Ok(None);
                }
                // More options is the same submission with its marker: the
                // typed values open the full form instead of being saved.
                if form.contains_key("more") {
                    self.dialog = Some(
                        Dialog::new(slot.kind, None, &slot.clock)
                            .at(slot.start, slot.end, slot.follows)
                            .titled(&slot.title)
                            .assigned(slot.assignee),
                    );
                    return Ok(None);
                }
                let mut dialog = Dialog::new(slot.kind, None, &slot.clock)
                    .at(slot.start, slot.end, slot.follows)
                    .titled(&slot.title)
                    .assigned(slot.assignee.clone());
                let pages = self.pages.shared();
                // The compact draft already read its fields into the dialog;
                // the submit reads only what the full form posts.
                let saved = dialog
                    .submit(db, &pages, scope, credential, &serde_json::json!({}))
                    .await?;
                match saved {
                    Some(id) => {
                        let message = dialog.created_message();
                        return Ok(Some(LiveBody {
                            redirect: Some(format!("/activities/{id}")),
                            flash: Some((StatusKind::Success, message)),
                            ..LiveBody::default()
                        }));
                    }
                    None => {
                        // The compact draft names the interval start and end;
                        // the full form names each kind's own fields.
                        for (field, messages) in dialog.take_errors() {
                            let key = match field.as_str() {
                                "starts_at" | "due_at" => "start".to_owned(),
                                "ends_at" => "end".to_owned(),
                                _ => field,
                            };
                            slot.errors.entry(key).or_default().extend(messages);
                        }
                        slot.notice = dialog.take_notice();
                        self.slot = Some(slot);
                    }
                }
            }
            board::MOVE_OPEN => {
                self.board_moving = board::card_id(value).map(str::to_owned);
                self.board_errors.clear();
                self.board_notice = None;
            }
            board::MOVE_CANCEL => {
                self.board_moving = None;
                self.board_errors.clear();
            }
            board::MORE => {
                if let Some(column) = board::column_key(value) {
                    self.board.show_more(column);
                }
            }
            board::MOVE | board::MOVE_SUBMIT => {
                let outcome = match BoardMove::from_event(value) {
                    Ok(change) => {
                        self.set_status(db, scope, credential, name, &change)
                            .await?
                    }
                    Err(sentence) => Err(sentence),
                };
                match outcome {
                    Ok(message) => {
                        self.board_notice = Some((StatusKind::Success, message));
                        self.board_moving = None;
                        self.board_errors.clear();
                    }
                    Err(message) if name == board::MOVE_SUBMIT => {
                        self.board_errors = vec![message];
                    }
                    Err(message) => self.board_notice = Some((StatusKind::Error, message)),
                }
            }
            "request_delete_series" => self.open_series_delete(db, scope, value).await?,
            "cancel_delete_series" => self.series_delete = None,
            "delete_series" => self.delete_series(db, scope, credential, value).await?,
            calendar::MOVE_OPEN => {
                let clock = Clock::new(db, &self.pages, scope, self.zone.zone.as_deref()).await?;
                self.move_errors.clear();
                self.notice = None;
                self.moving = if clock.ready {
                    calendar::item_id(value).map(|id| (id.to_owned(), clock.zone))
                } else {
                    self.notice = Some(CalendarNotice::Error(
                        "The browser time zone is not available yet. Try again.".into(),
                    ));
                    None
                };
            }
            calendar::MOVE_CANCEL => {
                self.moving = None;
                self.move_errors.clear();
            }
            calendar::MOVE | calendar::MOVE_SUBMIT => {
                let zone = if name == calendar::MOVE_SUBMIT {
                    self.moving.as_ref().map(|(_, zone)| zone.clone())
                } else {
                    let clock =
                        Clock::new(db, &self.pages, scope, self.zone.zone.as_deref()).await?;
                    (clock.ready && value["timezone"].as_str() == Some(clock.zone.as_str()))
                        .then_some(clock.zone)
                };
                let outcome = match zone {
                    Some(zone) => match CalendarMove::from_event(value, &zone) {
                        Ok(change) => {
                            self.reschedule(db, scope, credential, name, &change)
                                .await?
                        }
                        Err(sentence) => Err(sentence),
                    },
                    None => Err("The calendar time zone changed. Start the move again.".to_owned()),
                };
                match outcome {
                    Ok(notice) => {
                        self.notice = Some(notice);
                        self.moving = None;
                        self.move_errors.clear();
                    }
                    Err(message) if name == calendar::MOVE_SUBMIT => {
                        self.move_errors = vec![message];
                    }
                    Err(message) => self.notice = Some(CalendarNotice::Error(message)),
                }
            }
            "clear" => {
                self.related = None;
                self.series = None;
                self.list.apply_filters(&HashMap::from([
                    ("search".into(), String::new()),
                    ("kind".into(), "all".into()),
                    ("state".into(), "all".into()),
                    ("mine".into(), "any".into()),
                    ("tag".into(), String::new()),
                    ("exclude_tag".into(), String::new()),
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
                if let ColumnsOutcome::Sort(key) = self.columns.handle(&values) {
                    self.list.next_sort(&key);
                }
            }
            "new" => {
                if !self.pages.activities.may_create(db, scope).await? {
                    self.flash = Some((
                        StatusKind::Error,
                        "You do not have permission to create activities.".into(),
                    ));
                } else if !super::has_filing_company(scope) {
                    self.flash = Some((StatusKind::Error, super::NO_DESK.into()));
                } else {
                    let kind = match value["kind"].as_str() {
                        Some("call") => Shape::Call,
                        Some("meeting") => Shape::Meeting,
                        Some("note") => Shape::Note,
                        _ => Shape::Task,
                    };
                    let related = match &self.related {
                        Some(r) => self
                            .pages
                            .records
                            .resolve(db, scope, std::slice::from_ref(r))
                            .await?
                            .into_iter()
                            .next()
                            .filter(|r| r.label.is_some()),
                        None => None,
                    };
                    self.slot = None;
                    let clock =
                        Clock::new(db, &self.pages, scope, self.zone.zone.as_deref()).await?;
                    self.dialog = Some(Dialog::new(kind, related, &clock).on_record());
                }
            }
            "close_modal" => self.dialog = None,
            "save_event" => {
                let pages = self.pages.shared();
                let Some(dialog) = &mut self.dialog else {
                    return Ok(None);
                };
                if dialog.submit_event() != name {
                    return Err(Error::Invalid);
                }
                if let Some(id) = dialog.submit(db, &pages, scope, credential, value).await? {
                    let message = dialog.created_message();
                    self.dialog = None;
                    return Ok(Some(LiveBody {
                        redirect: Some(format!("/activities/{id}")),
                        flash: Some((StatusKind::Success, message)),
                        ..LiveBody::default()
                    }));
                }
            }
            "request_close" => {
                let id = value["id"]
                    .as_str()
                    .and_then(|v| v.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                let activity = self.pages.activities.get(db, scope, id).await?;
                self.confirm = Some((activity.id, activity.title, activity.version));
            }
            "cancel_close" => self.confirm = None,
            "close" => {
                let Some((id, title, version)) = self.confirm.take() else {
                    return Ok(None);
                };
                let call = self
                    .pages
                    .call(scope, credential, "close", "core.activity.close");
                self.flash = Some(
                    match self
                        .pages
                        .contracts
                        .submit(db, &call, serde_json::json!({"id": id, "version": version}))
                        .await
                    {
                        Ok(_) => (StatusKind::Success, format!("“{title}” marked done.")),
                        Err(error) => match refusal(error, DONE_FORBIDDEN, DONE_FAILED)? {
                            Refusal::Message(message) => (StatusKind::Error, message),
                            Refusal::Fields(fields) => (StatusKind::Error, sentences(&fields)),
                        },
                    },
                );
            }
            "clear-flash" => self.flash = None,
            _ => return Err(Error::Invalid),
        }
        Ok(None)
    }

    async fn row(
        &self,
        db: &Db,
        scope: &Scope,
        clock: &Clock,
        activity: &Activity,
        related: Option<&bilibi_records::Resolved>,
        names: &HashMap<i64, String>,
        soon: jiff::SignedDuration,
    ) -> Result<FlexRow> {
        let id = activity.id.to_string();
        let mut kind = render(Icon {
            name: icon(activity.shape()),
            class: "size-4",
        })?;
        kind.push(&Html::text(&format!(" {}", activity.shape().label())));
        let mut row = FlexRow::new(&id)
            .slot(
                "title",
                render(RecordLink {
                    workspace: self.framed,
                    kind: crate::MODULE,
                    record_id: &id,
                    href: &format!("/activities/{id}"),
                    class: "font-medium text-ink-strong hover:underline",
                    body: Html::text(&activity.title),
                })?,
            )
            .slot("kind", kind)
            .slot("status", status_badge(activity, soon)?)
            .slot(
                "related",
                match related {
                    Some(resolved) => {
                        render(resolved.pill(format!("activities-{id}-related"), self.framed))?
                    }
                    None => Html::text("—"),
                },
            )
            .slot(
                "assignee",
                Html::text(
                    names
                        .get(&activity.assignee_user_id)
                        .map_or("—", String::as_str),
                ),
            );
        // A task without a due date has no time: the day it was created is
        // not when it happens.
        row.cells.insert(
            "when".into(),
            if activity.shape() == Shape::Task && activity.due_at.is_none() {
                bilibi_ui::flex_table::Cell::text("No due date")
            } else {
                bilibi_ui::flex_table::Cell::instant(clock.instant(activity.when()))
            },
        );
        if !activity.is_closed()
            && activity.shape().closing().is_some()
            && self.pages.activities.may_edit(db, scope, activity).await?
        {
            row.actions.push(&render(IconButton {
                id: &format!("activities-close-{id}"),
                aria_label: &format!("Mark done for {}", activity.title),
                event: "request_close",
                name: "id",
                value: &id,
                class: "ui-named-action",
                ..IconButton::new("check-circle", "Mark done")
            })?);
        }
        if activity.series_id.is_some()
            && self.pages.activities.may_edit(db, scope, activity).await?
        {
            row.actions.push(&render(IconButton {
                id: &format!("activities-delete-series-{id}"),
                event: "request_delete_series",
                name: "id",
                value: &id,
                title: "Delete series",
                ..IconButton::delete("Delete series")
            })?);
        }
        row.dom_id = Some(format!("activities-{id}"));
        Ok(row)
    }

    fn calendar_notice(&self, clock: &Clock) -> Result<Option<(StatusKind, Html)>> {
        Ok(match &self.notice {
            Some(CalendarNotice::Error(message)) => Some((StatusKind::Error, Html::text(message))),
            Some(CalendarNotice::Moved { title, at }) => {
                let mut message = Html::text(&format!("“{title}” moved to "));
                message.push(&clock.time("activities-calendar-moved-at", *at)?);
                message.push(&Html::text("."));
                Some((StatusKind::Success, message))
            }
            None => None,
        })
    }

    /// A calendar drop, resize or Move dialog: the new time through the
    /// change contract, with the version the calendar drew. `Err` is the
    /// sentence the page shows; the item stays where the server drew it.
    async fn reschedule(
        &self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        change: &CalendarMove,
    ) -> Result<std::result::Result<CalendarNotice, String>> {
        let missing = || Ok(Err("The activity could not be found.".to_owned()));
        let (Ok(id), Ok(version)) = (change.id.parse::<i64>(), change.version.parse::<i64>())
        else {
            return missing();
        };
        let activity = match self.pages.activities.get(db, scope, id).await {
            Ok(activity) => activity,
            Err(Error::NotFound | Error::Forbidden) => return missing(),
            Err(error) => return Err(error),
        };
        if change
            .lane
            .as_ref()
            .is_some_and(|lane| *lane != activity.assignee_user_id.to_string())
        {
            return Ok(Err(
                "To give it to someone else, change Assigned to on its page.".to_owned(),
            ));
        }
        let CalendarWhen::Timed { start, end } = change.when else {
            return Ok(Err("Drop it on a time of day.".to_owned()));
        };
        let patch = match activity.shape() {
            Shape::Call | Shape::Meeting => {
                serde_json::json!({"starts_at": start.to_string(), "ends_at": end.to_string()})
            }
            Shape::Task => {
                let mut patch = serde_json::json!({"due_at": start.to_string()});
                // The start keeps its distance from the due time.
                if let (Some(due), Some(begin)) = (activity.due_at, activity.start_at) {
                    if let Ok(moved) = begin.checked_add(start.duration_since(due)) {
                        patch["start_at"] = serde_json::json!(moved.to_string());
                    }
                }
                patch
            }
            Shape::Note => return Ok(Err("A note has no time to move.".to_owned())),
        };
        let call = self
            .pages
            .call(scope, credential, event, "core.activity.update");
        match self
            .pages
            .contracts
            .submit(
                db,
                &call,
                serde_json::json!({"id": id, "version": version, "patch": patch}),
            )
            .await
        {
            Ok(_) => Ok(Ok(CalendarNotice::Moved {
                title: activity.title,
                at: start,
            })),
            Err(error) => Ok(Err(
                match refusal(
                    error,
                    "You do not have permission to move this activity.",
                    "The activity was not moved. Try again.",
                )? {
                    Refusal::Message(message) => message,
                    Refusal::Fields(fields) => sentences(&fields),
                },
            )),
        }
    }

    /// The activities in the calendar's range, drawn by base/ui `Calendar`
    /// with the work calendar's non-working days marked. Returns the HTML,
    /// its address query and how many items it drew.
    async fn calendar_view(
        &self,
        db: &Db,
        scope: &Scope,
        clock: &Clock,
        mut query: HashMap<String, String>,
    ) -> Result<(Html, HashMap<String, String>, usize)> {
        let now = jiff::Timestamp::now();
        let local_now = now.to_zoned(clock.tz());
        let today = local_now.date();
        // The view and date decide the range; the lanes come from what it holds.
        let probe = CalendarState::parse(&self.calendar_query, today, &[]);
        let (from, to) = probe.range(&clock.zone).ok_or(Error::Internal)?;
        if probe.view == calendar::CalendarView::Year {
            // A year is drawn from a count of each day, not from the items.
            return self.year_view(db, scope, clock, query, today, to).await;
        }
        let mut filter = self.filter();
        filter.between = Some((from, to));
        filter.sort = Sort::When;
        filter.descending = false;
        filter.page = 1;
        filter.page_size = crate::CALENDAR_LIMIT;
        let page = self.pages.activities.list(db, scope, &filter).await?;
        let me = scope.user();
        let mut people: Vec<i64> = page
            .entries
            .iter()
            .map(|a| a.assignee_user_id)
            .filter(|id| *id != me)
            .collect();
        people.sort_unstable();
        people.dedup();
        let names = self.pages.names(db, scope, &people).await?;
        let mut lanes = vec![CalendarLane::new(me.to_string(), &scope.user_name)];
        lanes.extend(people.iter().map(|id| {
            let label = names
                .get(id)
                .cloned()
                .unwrap_or_else(|| format!("Account {id}"));
            CalendarLane::new(id.to_string(), label)
        }));
        let state = CalendarState::parse(&self.calendar_query, today, &lanes);
        let shown: Vec<String> = state
            .shown_lanes(&lanes)
            .into_iter()
            .map(|lane| lane.key.clone())
            .collect();
        let may_create = self.pages.activities.may_create(db, scope).await?;
        let edit_all = may_create && self.pages.activities.may_edit_all(db, scope).await?;
        let soon = self.pages.activities.imminent_window(db, scope).await?;
        let mut items = Vec::new();
        for a in &page.entries {
            let lane = a.assignee_user_id.to_string();
            if state.view == calendar::CalendarView::Shared && !shown.contains(&lane) {
                continue;
            }
            let item = match (a.shape(), a.starts_at, a.ends_at, a.due_at) {
                (Shape::Call | Shape::Meeting, Some(start), Some(end), _) => {
                    CalendarItem::timed(a.id.to_string(), a.title.clone(), start, end)
                }
                (Shape::Task, _, _, Some(due)) => CalendarItem::timed(
                    a.id.to_string(),
                    a.title.clone(),
                    due,
                    due + jiff::SignedDuration::from_mins(crate::TASK_MINUTES),
                ),
                _ => continue,
            }
            // The first tag colours it, so a tag reads the same on every
            // event; without one the kind's own colour stands.
            .kind(
                a.shape().label(),
                a.tags
                    .first()
                    .map_or(tone(a.shape()), |code| tag_tone(code)),
            )
            .href(format!("/activities/{}", a.id))
            .urgency(urgency(a, now, soon))
            .lane(lane);
            let own = a.created_by == me || a.assignee_user_id == me;
            let item = if may_create && (own || edit_all) && !a.is_closed() {
                let item = item.movable(a.version.to_string());
                if a.shape().timed() {
                    item.resizable()
                } else {
                    item
                }
            } else {
                item
            };
            items.push(item);
        }
        let marks = self.day_marks(db, scope, &state.dates()).await?;
        query.insert("display".into(), "calendar".into());
        let count = items.len();
        let mut drawn = Calendar::new(
            "activities-calendar",
            "/activities",
            state.clone(),
            clock.zone.clone(),
            today,
        );
        drawn.query = query.clone();
        drawn.lanes = lanes;
        // Anchor this week on the viewer's current hour. For another range,
        // show the first appointment, with the same local-hour fallback if empty.
        let focus_hour = if from <= now && now < to {
            local_now.hour()
        } else {
            items
                .iter()
                .filter_map(|item| match item.when {
                    CalendarWhen::Timed { start, .. } => Some(start.max(from)),
                    CalendarWhen::AllDay { .. } => None,
                })
                .min()
                .map_or(local_now.hour(), |start| start.to_zoned(clock.tz()).hour())
        };
        drawn.focus_hour = Some(focus_hour as u8);
        drawn.items = items;
        drawn.day_marks = marks;
        drawn.follows_browser_zone = clock.display.mode == bilibi_datetime::Mode::Local;
        let can_file = may_create && super::has_filing_company(scope);
        drawn.creatable = can_file;
        drawn.add_above = can_file;
        if let Some((id, zone)) = &self.moving {
            drawn.moving = Some(id.clone());
            drawn.move_timezone = Some(zone.clone());
        }
        drawn.notice = self.calendar_notice(clock)?.or_else(|| {
            (page.total > page.entries.len() as i64).then(|| {
                (
                    StatusKind::Warning,
                    Html::text(&format!(
                        "Showing the first {} of {} activities in this range. Narrow the view or the filters to see the rest.",
                        page.entries.len(),
                        page.total
                    )),
                )
            })
        });
        drawn.move_errors = self.move_errors.clone();
        let html = drawn.render().map_err(|_| Error::Internal)?;
        query.extend(state.to_params());
        Ok((html, query, count))
    }

    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        let client = db.get().await?;
        let words = bilibi_grid::RecordWords::load(&**client, scope, "activities").await?;
        db.release();

        let clock = Clock::new(db, &self.pages, scope, self.zone.zone.as_deref()).await?;
        let may_create = self.pages.activities.may_create(db, scope).await?;
        let can_file = may_create && super::has_filing_company(scope);
        let mut actions = Html::EMPTY;
        if can_file {
            for (kind, label) in [
                ("call", "Log call"),
                ("meeting", "New meeting"),
                ("task", "New task"),
                ("note", "New note"),
            ] {
                actions.push(&render(Button {
                    id: &format!("activities-new-{kind}"),
                    button_type: "button",
                    event: "new",
                    name: "kind",
                    value: kind,
                    variant: if kind == "task" {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::default()
                    },
                    body: Html::text(label),
                    ..Button::default()
                })?);
            }
        }
        let mut flash = NO_FLASH;
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => flash.success = message,
                _ => flash.error = message,
            }
        }
        let mut body = render(FlashGroup {
            id: "activities-flash",
            flash,
        })?;
        let subtitle = match (&self.related, self.series) {
            (Some(_), _) => "About one record. Clear the filters to see every activity.",
            (None, Some(_)) => {
                "The occurrences of one repeating series. Clear the filters to see every activity."
            }
            (None, None) => "",
        };
        body.push(&render(Header {
            title: Html::text("Calendar"),
            subtitle,
            actions,
            ..Header::default()
        })?);
        if may_create && !can_file {
            body.push(&super::no_desk_alert(db, scope, "activities-no-desk").await?);
        }
        body.push(&render(Tabs {
            id: "activities-display",
            label: "Show activities as",
            class: "ui-after",
            tabs: vec![
                Tab {
                    id: "activities-display-calendar",
                    ..Tab::button(
                        "display",
                        "calendar",
                        "Calendar",
                        self.display == Display::Calendar,
                    )
                },
                Tab {
                    id: "activities-display-list",
                    ..Tab::button("display", "list", "List", self.display == Display::Table)
                },
                Tab {
                    id: "activities-display-board",
                    ..Tab::button(
                        "display",
                        "board",
                        "Status tiles",
                        self.display == Display::Board,
                    )
                },
            ],
        })?);
        let form = self.list.filters_form();
        // The tag filter offers the tenant's own list, so a tag is chosen by
        // its label and matched by its code.
        let connection = db.get().await?;
        let mut tag_options = vec![("Any tag".to_owned(), String::new())];
        tag_options.extend(
            self.pages
                .picklists
                .choices(&**connection, scope, crate::TAGS, None)
                .await?
                .into_iter()
                .map(|choice| (choice.label, choice.value)),
        );
        db.release();
        let mut controls = vec![
            ToolbarControl::search(
                "activities-search",
                "search",
                "Search activities",
                &form["search"],
                "Search by subject...",
            ),
            ToolbarControl::select(
                "activities-kind",
                "kind",
                "Shape",
                &form["kind"],
                choices(&[
                    ("All kinds", "all"),
                    ("Calls", "call"),
                    ("Meetings", "meeting"),
                    ("Tasks", "task"),
                    ("Notes", "note"),
                ]),
            )
            .grid_field("activities.kind"),
            ToolbarControl::select(
                "activities-state",
                "state",
                "Open or closed",
                &form["state"],
                choices(&[
                    ("Open", "open"),
                    ("Closed", "closed"),
                    ("Open and closed", "all"),
                ]),
            ),
            ToolbarControl::select(
                "activities-mine",
                "mine",
                "Whose",
                &form["mine"],
                choices(&[
                    ("Everyone's I may see", "any"),
                    ("Assigned to me", "assignee"),
                    ("I am a guest", "guest"),
                    ("My to-do activities", "todo"),
                ]),
            ),
            ToolbarControl::select(
                "activities-tag",
                "tag",
                "Tag",
                &form["tag"],
                choices(&tag_options),
            ),
        ];
        if self.display == Display::Board {
            // The tiles are the tasks, closed ones in their own columns.
            controls.retain(|control| {
                !matches!(control.id.as_str(), "activities-kind" | "activities-state")
            });
        }
        body.push(&render(FilterToolbar::new("activities-filters", controls))?);
        let mut query = HashMap::new();
        let rows = match self.display {
            Display::Calendar => {
                let (html, shown, count) = self
                    .calendar_view(db, scope, &clock, self.address())
                    .await?;
                body.push(&html);
                query = shown;
                count
            }
            Display::Board => {
                let (html, shown, count) = self.board_view(db, scope, &clock).await?;
                body.push(&html);
                query = shown;
                count
            }
            Display::Table => {
                let mut tag_labels: HashMap<String, String> = tag_options
                    .iter()
                    .filter(|(_, code)| !code.is_empty())
                    .map(|(label, code)| (code.clone(), label.clone()))
                    .collect();
                let (card, count) = self
                    .table_view(db, scope, &clock, &mut tag_labels, may_create)
                    .await?;
                body.push(&card);
                count
            }
        };
        if let Some(slot) = &self.slot {
            body.push(&self.slot_dialog(&clock, slot)?);
        }
        if let Some(open) = &self.series_delete {
            body.push(&series_delete::dialog(&open.title, &open.errors, false)?);
        }
        if let Some((_, title, _)) = &self.confirm {
            body.push(&render(ConfirmDialog {
                id: "activities-confirm",
                consequence: &format!("“{title}” will be marked done."),
                detail: "A call or meeting is marked held, a task completed.",
                confirm: "Mark done",
                working: "Marking done…",
                confirm_event: "close",
                cancel_event: "cancel_close",
            })?);
        }
        if let Some(dialog) = &self.dialog {
            body.push(&dialog.render(
                &self.pages,
                scope,
                &words,
                "activities-new",
                "close_modal",
                self.framed,
            )?);
        }
        let region = render(Region {
            id: "activities-region",
            target: false,
            timezone_request: self.zone.request(),
            body,
        })?;
        let html = render(bilibi_ui::Page {
            id: "activities-index",
            body: region,
            ..bilibi_ui::Page::default()
        })?
        .to_string();
        if self.display == Display::Table {
            query = self.address();
            query.insert("display".into(), "list".into());
        }
        Ok(LiveBody {
            html,
            query,
            rows,
            ..LiveBody::default()
        })
    }

    /// The list's own address: its filters, sort and page, and the record
    /// or series it is narrowed to.
    fn address(&self) -> HashMap<String, String> {
        let mut query = self.list.to_params();
        if let Some(related) = &self.related {
            query.insert("related".into(), format!("{}:{}", related.kind, related.id));
        }
        if let Some(series) = self.series {
            query.insert("series".into(), series.to_string());
        }
        query
    }

    /// The table of one page of activities, with its pagination.
    async fn table_view(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        clock: &Clock,
        tag_labels: &mut HashMap<String, String>,
        may_create: bool,
    ) -> Result<(Html, usize)> {
        let mut page = self
            .pages
            .activities
            .list(db, scope, &self.filter())
            .await?;
        let total_pages = (page.total.max(0) as u64).div_ceil(self.list.page_size);
        if self.list.clamp_to_last_page(total_pages, true) {
            page = self
                .pages
                .activities
                .list(db, scope, &self.filter())
                .await?;
        }
        let references: Vec<Reference> = page
            .entries
            .iter()
            .filter_map(|a| a.related.clone())
            .collect();
        let named = self.pages.records.resolve(db, scope, &references).await?;
        let mut named = named.iter();
        let users: Vec<i64> = page.entries.iter().map(|a| a.assignee_user_id).collect();
        let names = self.pages.names(db, scope, &users).await?;
        if self.columns.visible_ids().contains(&"tags") {
            let missing: Vec<String> = page
                .entries
                .iter()
                .flat_map(|a| &a.tags)
                .filter(|code| !tag_labels.contains_key(code.as_str()))
                .cloned()
                .collect();
            if !missing.is_empty() {
                let client = db.get().await?;
                for code in missing {
                    if tag_labels.contains_key(&code) {
                        continue;
                    }
                    let text = self
                        .pages
                        .picklists
                        .label(&**client, scope, crate::TAGS, &code)
                        .await?
                        .map_or_else(
                            || code.clone(),
                            |label| {
                                if label.retired {
                                    format!("{} (retired)", label.text)
                                } else {
                                    label.text
                                }
                            },
                        );
                    tag_labels.insert(code, text);
                }
                db.release();
            }
        }
        let soon = self.pages.activities.imminent_window(db, scope).await?;
        let mut rows = Vec::with_capacity(page.entries.len());
        for activity in &page.entries {
            let related = activity.related.as_ref().and_then(|_| named.next());
            let mut row = self
                .row(db, scope, clock, activity, related, &names, soon)
                .await?;
            let tags: String = activity
                .tags
                .iter()
                .map(|code| tag_labels.get(code).map_or(code.as_str(), String::as_str))
                .collect::<Vec<_>>()
                .join(", ");
            row.cells
                .insert("tags".into(), bilibi_ui::flex_table::Cell::text(tags));
            rows.push(row);
        }

        let counts = PageCounts::new(
            self.list.page,
            self.list.page_size,
            page.total.max(0) as u64,
        );
        ACTIVITIES
            .load(
                db,
                scope,
                &mut self.columns,
                page.entries.iter().map(|activity| activity.id),
            )
            .await?;
        let mut table = FlexTable::new("activities", self.columns.flex_columns(), rows)
            .sorted(self.list.sort_by.as_deref(), self.list.sort_dir)
            .pagination(Pagination::new("activities-pagination", counts, &SIZES));
        table.event = "grid";
        table.sort_event = "sort";
        self.columns.apply_to(&mut table);
        table.caption = "Activities";
        table.actions = true;
        table.framed = false;
        if page.entries.is_empty() {
            let filtered = !self.list.search.trim().is_empty()
                || self.list.filters["kind"] != "all"
                || self.list.filters["mine"] != "any"
                || !self.list.filters["tag"].is_empty()
                || !self.list.filters["exclude_tag"].is_empty()
                || self.list.filters["state"] == "closed"
                || self.related.is_some()
                || self.series.is_some();
            table.empty = Some(TableEmpty::State(if filtered {
                let clear = render(Button {
                    id: "activities-clear",
                    button_type: "button",
                    event: "clear",
                    body: Html::text("Clear filters"),
                    ..Button::default()
                })?;
                EmptyState::missing(
                    "No activities match",
                    "Clear the filters to see every activity you may see.",
                )
                .action(clear)
            } else {
                if may_create && super::has_filing_company(scope) {
                    EmptyState::missing(
                        "No activities yet",
                        "Add a task, call, meeting or note to track work here.",
                    )
                    .action(render(Button {
                        id: "activities-new-task-empty",
                        button_type: "button",
                        event: "new",
                        name: "kind",
                        value: "task",
                        variant: ButtonVariant::Primary,
                        body: Html::text("New task"),
                        ..Button::default()
                    })?)
                } else if may_create {
                    EmptyState::missing(
                        "No activities yet",
                        "Activities are filed under the company on your desk. You have no desk yet.",
                    )
                } else {
                    EmptyState::missing(
                        "No activities yet",
                        "Add a task, call, meeting or note to track work here.",
                    )
                }
            }));
        }
        let card = render(Card {
            id: "activities-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?;
        Ok((card, page.entries.len()))
    }
}
impl LiveState<Scope, Error> for Index {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(query) => {
                    self.list =
                        ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?;
                    self.related = related(query);
                    self.series = series(query);
                    self.display = Display::parse(query);
                    self.calendar_query = calendar_query(query);
                    self.notice = None;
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
            self.view(request.db, request.scope).await
        })
    }
}
