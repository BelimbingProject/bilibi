//! The Activities list's status tiles (`display=board`) and the free-slot
//! chooser of its calendar: reading the tasks into base/ui `Board` columns,
//! the tile drop and Move dialog that set a task's status through
//! `core.activity.update`, and the dialog that asks which kind a free
//! calendar slot is for. A child of `list.rs`, so it shares `Index`'s state.
use super::Index;
use crate::web::{availability, refusal, render, sentences, urgency, Clock, Refusal};
use crate::{Activity, Filter, Shape, Sort, State, Status};
use askama::Template;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    board::{Board, BoardCard, BoardColumn, BoardMove},
    calendar::{CalendarSlot, CalendarWhen},
    choices, Alert, Button, ButtonVariant, Field, Form, Html, InputKind, StatusKind,
};
use std::collections::HashMap;

/// The open tasks the status tiles read, the most pressing first: more is
/// refused with a notice.
const BOARD_TASKS: i64 = 300;
/// The closed tasks they read, the latest first, so a tenant's history
/// never crowds the open work off the tiles.
const BOARD_CLOSED: i64 = 100;
/// A slot chosen on the calendar with no end of its own starts at 09:00 and
/// lasts an hour.
const SLOT_HOUR: i64 = 9;

#[derive(Template)]
#[template(
    source = r#"{% import "dialog.html" as ui %}{% call ui::modal(id="activities-slot-modal", title="Add at this time", cancel_event="cancel_slot", width=bilibi_ui::ModalWidth::Compact, description_html=summary) %}{{ form }}{% endcall %}"#,
    ext = "html"
)]
struct SlotDialog {
    summary: Html,
    form: Html,
}

/// A free calendar slot waiting for its kind: its start and end, and whose
/// lane of the shared view it was chosen on (their account and name), when
/// that is not the reader's own.
pub(super) struct Slot {
    pub(super) clock: Clock,
    pub start: jiff::Timestamp,
    pub end: jiff::Timestamp,
    /// How far after Starts the pre-filled Ends stays; `None` once the person
    /// edits Ends.
    pub follows: Option<jiff::SignedDuration>,
    pub assignee: Option<(i64, String)>,
    /// The title typed in the slot's compact draft, kept when the reader asks
    /// for More options so the full form opens with it.
    pub title: String,
    /// The kind the draft was last saved or expanded as.
    pub kind: Shape,
    pub companies: Vec<(i64, String)>,
    pub company_id: String,
    pub picker_shown: bool,
    /// The field errors of a refused save, by field key.
    pub errors: std::collections::BTreeMap<String, Vec<String>>,
    /// The owner's message for a refusal that names no field.
    pub notice: String,
}

impl Slot {
    /// A just-chosen slot: an untitled meeting whose Ends follows Starts.
    pub(super) fn new(
        clock: Clock,
        start: jiff::Timestamp,
        end: jiff::Timestamp,
        assignee: Option<(i64, String)>,
    ) -> Self {
        Self {
            clock,
            start,
            end,
            follows: Some(end.duration_since(start)),
            assignee,
            title: String::new(),
            kind: Shape::Meeting,
            companies: Vec::new(),
            company_id: String::new(),
            picker_shown: false,
            errors: Default::default(),
            notice: String::new(),
        }
    }
    pub(super) fn with_companies(mut self, scope: &Scope, companies: Vec<(i64, String)>) -> Self {
        self.picker_shown = crate::web::company::show_picker(scope, &companies);
        if let Some(id) = crate::web::company::default_company(scope, &companies) {
            self.company_id = id.to_string();
        }
        self.companies = companies;
        self
    }
    /// Reads the compact draft's fields: its title, kind, all-day box and its
    /// start and end (a date in a zone, or the date the all-day box keeps).
    pub(super) fn read(&mut self, form: &std::collections::HashMap<String, String>) -> Result<()> {
        self.errors.clear();
        self.notice.clear();
        if let Some(company_id) = form.get("company_id") {
            self.company_id = company_id.trim().to_owned();
        }
        if let Some(title) = form.get("title") {
            self.title = title.chars().take(160).collect();
        }
        if let Some(kind) = form.get("kind").and_then(|kind| Shape::parse(kind)) {
            self.kind = kind;
        }
        let mut time = |key: &str| -> Result<Option<jiff::Timestamp>> {
            match self
                .clock
                .parse(form.get(key).map(String::as_str).unwrap_or_default())
            {
                Ok(at) => Ok(at),
                Err(()) => {
                    self.errors
                        .entry(key.to_owned())
                        .or_default()
                        .push("is not a date and time".to_owned());
                    Ok(None)
                }
            }
        };
        if let Some(start) = time("start")? {
            self.start = start;
        }
        match time("end")? {
            Some(end) if end > self.start => self.end = end,
            Some(_) => {
                self.errors
                    .entry("end".to_owned())
                    .or_default()
                    .push("must be after the start".to_owned());
            }
            None => {}
        }
        Ok(())
    }
}

/// The tiles' columns: a task's statuses, each with how many of `tasks` hold it.
pub(super) fn board_columns(tasks: &[Activity]) -> Vec<BoardColumn> {
    Shape::Task
        .statuses()
        .iter()
        .map(|status| {
            let total = tasks.iter().filter(|a| a.status == Some(*status)).count();
            BoardColumn::new(status.code(), status.label(), total as u64)
        })
        .collect()
}

/// A chosen slot as start and end: a day cell (no time of its own) starts
/// at 09:00 in the reader's zone and lasts an hour.
pub(super) fn slot_times(slot: &CalendarSlot, clock: &Clock) -> (jiff::Timestamp, jiff::Timestamp) {
    match &slot.when {
        CalendarWhen::Timed { start, end } => (*start, *end),
        CalendarWhen::AllDay { first, .. } => {
            let zone = jiff::tz::TimeZone::get(&clock.zone).unwrap_or(jiff::tz::TimeZone::UTC);
            let start = first
                .at(SLOT_HOUR as i8, 0, 0, 0)
                .to_zoned(zone)
                .map(|zoned| zoned.timestamp())
                .unwrap_or_else(|_| jiff::Timestamp::now());
            (start, start + jiff::SignedDuration::from_hours(1))
        }
    }
}

impl Index {
    /// Whose lane a slot was chosen on, when it is another person's: the New
    /// dialog then starts assigned to them. The create contract still checks
    /// the account, as for any assignee the reader picks.
    pub(super) async fn slot_assignee(
        &self,
        db: &Db,
        scope: &Scope,
        slot: &CalendarSlot,
    ) -> Result<Option<(i64, String)>> {
        let Some(user) = slot
            .lane
            .as_deref()
            .and_then(|lane| lane.parse::<i64>().ok())
            .filter(|user| *user > 0 && *user != scope.user())
        else {
            return Ok(None);
        };
        let name = self.pages.names(db, scope, &[user]).await?.remove(&user);
        Ok(name.map(|name| (user, name)))
    }

    /// A tile dropped on another column, or the Move dialog: the task's
    /// status through the change contract, with the version the tile was
    /// drawn with. `Err` is the sentence the page shows.
    pub(super) async fn set_status(
        &self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        change: &BoardMove,
    ) -> Result<std::result::Result<String, String>> {
        let missing = || Ok(Err("The task could not be found.".to_owned()));
        let (Ok(id), Ok(version)) = (change.id.parse::<i64>(), change.version.parse::<i64>())
        else {
            return missing();
        };
        let activity = match self.pages.activities.get(db, scope, id).await {
            Ok(activity) => activity,
            Err(Error::NotFound | Error::Forbidden) => return missing(),
            Err(error) => return Err(error),
        };
        if activity.shape() != Shape::Task {
            return Ok(Err("Only a task has a status to move.".to_owned()));
        }
        if activity.status.map(Status::code) != Some(change.from.as_str()) {
            return Ok(Err(
                "The task moved since the page was drawn. Look at it again.".to_owned(),
            ));
        }
        let Some(to) = Status::parse(&change.to).filter(|to| Shape::Task.statuses().contains(to))
        else {
            return Ok(Err("Choose a column to move the task to.".to_owned()));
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
                serde_json::json!({"id": id, "version": version, "patch": {"status": to.code()}}),
            )
            .await
        {
            Ok(_) => Ok(Ok(format!("“{}” moved to {}.", activity.title, to.label()))),
            Err(error) => Ok(Err(
                match refusal(
                    error,
                    "move this task",
                    "The task was not moved. Try again.",
                )? {
                    Refusal::Message(message) => message,
                    Refusal::Fields(fields) => sentences(&fields),
                },
            )),
        }
    }

    /// The tasks as tiles in a column for each status, drawn by base/ui
    /// `Board`. Returns the HTML, its address query and how many tiles it
    /// drew.
    pub(super) async fn board_view(
        &self,
        db: &Db,
        scope: &Scope,
        clock: &Clock,
    ) -> Result<(Html, HashMap<String, String>, usize)> {
        let mut filter = self.filter();
        filter.kind = Some(Shape::Task);
        filter.sort = Sort::When;
        filter.page = 1;
        let open = Filter {
            state: State::Open,
            descending: false,
            page_size: BOARD_TASKS,
            ..filter.clone()
        };
        let closed = Filter {
            state: State::Closed,
            descending: true,
            page_size: BOARD_CLOSED,
            ..filter
        };
        let open = self.pages.activities.list(db, scope, &open).await?;
        let closed = self.pages.activities.list(db, scope, &closed).await?;
        let total = open.total + closed.total;
        let mut entries = open.entries;
        entries.extend(closed.entries);
        let columns = board_columns(&entries);
        let mut state = self.board.clone();
        state.read_column(&self.calendar_query, &columns);
        let me = scope.user();
        let people: Vec<i64> = entries.iter().map(|a| a.assignee_user_id).collect();
        let names = self.pages.names(db, scope, &people).await?;
        let may_create = self.pages.activities.may_create(db, scope).await?;
        let edit_all = may_create && self.pages.activities.may_edit_all(db, scope).await?;
        let targets: Vec<&str> = Shape::Task
            .statuses()
            .iter()
            .map(|status| status.code())
            .collect();
        let now = jiff::Timestamp::now();
        let soon = self.pages.activities.imminent_window(db, scope).await?;
        let mut drawn = Board::new("activities-board", "/activities", state.clone(), columns);
        drawn.query = self.address();
        drawn.query.insert("display".into(), "board".into());
        for a in &entries {
            let Some(status) = a.status else { continue };
            let mut card = BoardCard::new(a.id.to_string(), status.code(), a.title.clone())
                .href(format!("/activities/{}", a.id))
                .urgency(urgency(a, now, soon));
            if let Some(due) = a.due_at {
                let mut fact = Html::text("Due ");
                fact.push(&clock.time(&format!("activities-board-{}-due", a.id), due)?);
                card = card.fact_html(fact);
            }
            card = card.fact(format!(
                "Assigned to {}",
                if a.assignee_user_id == me {
                    "me"
                } else {
                    names.get(&a.assignee_user_id).map_or("—", String::as_str)
                }
            ));
            let own = a.created_by == me || a.assignee_user_id == me;
            if may_create && (own || edit_all) {
                card = card.movable(a.version.to_string(), targets.iter().copied());
            }
            drawn.cards.push(card);
        }
        drawn.moving = self.board_moving.clone();
        drawn.move_errors = self.board_errors.clone();
        drawn.notice = self.board_notice.clone().or_else(|| {
            (total > entries.len() as i64).then(|| {
                (
                    StatusKind::Warning,
                    format!(
                        "Showing {} of {} tasks: the open ones by due time, then the latest closed ones. Search or choose Assigned to me to narrow them.",
                        entries.len(),
                        total
                    ),
                )
            })
        });
        let html = drawn.render().map_err(|_| Error::Internal)?;
        let mut query = self.address();
        query.insert("display".into(), "board".into());
        query.extend(state.to_params());
        Ok((html, query, entries.len()))
    }

    /// The compact draft a free calendar slot opens: a title, what it is
    /// (a meeting, a call or a task) and whether it is all day or an
    /// interval, saved straight through the kind's own create contract.
    /// More options carries every typed value into the full form instead.
    pub(super) async fn slot_dialog(
        &self,
        db: &Db,
        scope: &Scope,
        clock: &Clock,
        slot: &Slot,
    ) -> Result<Html> {
        let mut summary = clock.time("activities-slot-summary-start", slot.start)?;
        summary.push(&Html::text(" to "));
        summary.push(&clock.time("activities-slot-summary-end", slot.end)?);
        if let Some((_, name)) = &slot.assignee {
            summary.push(&Html::text(&format!(", assigned to {name}")));
        }
        summary.push(&Html::text("."));
        let mut body = Html::EMPTY;
        if !slot.notice.is_empty() {
            body.push(&render(Alert {
                kind: StatusKind::Error,
                id: "activities-slot-notice",
                body: Html::text(&slot.notice),
                ..Alert::default()
            })?);
        }
        body.push(&render(
            Field::in_form("slot", "title")
                .id("activities-slot-title")
                .label("Title")
                .value(&slot.title)
                .required()
                .attr("maxlength", "160")
                .errors(slot.errors.get("title").cloned().unwrap_or_default())
                .attr("autofocus", "autofocus"),
        )?);
        if slot.picker_shown {
            let errors = slot
                .errors
                .get("company_id")
                .or_else(|| slot.errors.get("company"))
                .map(|msgs| {
                    msgs.iter()
                        .map(|m| bilibi_ui::error_sentence("Company", m))
                        .collect()
                })
                .unwrap_or_default();
            body.push(&render(crate::web::company::picker(
                "activities-slot",
                "slot",
                &slot.company_id,
                &slot.companies,
                errors,
            ))?);
        }
        body.push(&render(
            Field::in_form("slot", "kind")
                .id("activities-slot-kind")
                .label("What")
                .kind(InputKind::Select)
                .value(slot.kind.code())
                .options(choices(&[
                    ("A meeting", "meeting"),
                    ("A call", "call"),
                    ("A task", "task"),
                ])),
        )?);
        body.push(&render(
            Field::in_form("slot", "start")
                .id("activities-slot-start")
                .label("Starts")
                .kind(InputKind::DatetimeLocal)
                .value(slot.clock.local(Some(slot.start)))
                .hint(slot.clock.hint()),
        )?);
        let mut ends = Field::in_form("slot", "end")
            .id("activities-slot-end")
            .label("Ends")
            .kind(InputKind::DatetimeLocal)
            .value(slot.clock.local(Some(slot.end)))
            .errors(slot.errors.get("end").cloned().unwrap_or_default())
            .attr("data-edited-marker", "ends_typed");
        if let Some(length) = slot.follows {
            ends = ends
                .attr("data-follows", "slot[start]")
                .attr("data-follows-minutes", &length.as_mins().to_string());
        }
        body.push(&render(ends)?);
        if let Some((user, _)) = slot
            .assignee
            .as_ref()
            .filter(|_| slot.kind.timed() && slot.errors.is_empty())
        {
            match availability::planned(
                &self.pages,
                db,
                scope,
                &slot.company_id,
                (slot.start, slot.end),
                &[*user],
            )
            .await
            {
                Ok(check) => {
                    if let Some(diary) = check.get(user) {
                        body.push(&render(bilibi_ui::Cluster {
                            parts: vec![availability::show(clock, "activities-slot", diary)?],
                        })?);
                    }
                }
                Err(Error::Forbidden) => (),
                Err(Error::Invalid) => body.push(&Html::text("Choose an active colleague.")),
                Err(error) => return Err(error),
            }
        }
        let mut actions = render(Button {
            id: "activities-slot-cancel",
            button_type: "button",
            event: "cancel_slot",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            id: "activities-slot-more",
            button_type: "submit",
            name: "slot[more]",
            value: "true",
            body: Html::text("More options"),
            ..Button::default()
        })?);
        actions.push(&render(Button {
            id: "activities-slot-save",
            button_type: "submit",
            variant: ButtonVariant::Primary,
            working: "Saving…",
            body: Html::text("Save"),
            ..Button::default()
        })?);
        let form = Form {
            id: "activities-slot-form",
            event: "slot_change",
            change: slot.assignee.is_some(),
            body,
            actions,
            ..Form::default()
        }
        .submit_event("slot_save")
        .map_err(|_| Error::Internal)?;
        render(SlotDialog { summary, form })
    }
}
