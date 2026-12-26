//! The Log call, New meeting, New task and New note dialog, shared by the list, the
//! record page (Mark done and create new) and the record panels. Changes keep the
//! server's draft; Enter or Save submits it to the kind's create contract.
use super::{refusal, reminder_choices, render, Clock, Pages, Refusal};
use crate::{Draft, Guest, Priority, Reference, Shape};
use askama::Template;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_records::{Hit, Resolved};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    choices, error_sentence, params, Alert, Button, ButtonVariant, Choice, ErrorSummary, Field,
    Fold, Html, InputKind, Modal, ModalWidth, MultiSelect, RecordPicker, StatusKind,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const FORM: &str = "activity";
const PICK_RELATED: &str = "draft_pick_related";
const CLEAR_RELATED: &str = "draft_clear_related";
/// The weekly days, a multi-select: posted as an array under this key.
const DAYS: &str = "activity[repeat_days][]";
/// Long text fields post up to this many characters.
const LIMIT: usize = 10_000;

#[derive(Template)]
#[template(path = "activities_form.html")]
struct FormView<'a> {
    id: &'a str,
    submit: &'a str,
    actions: Html,
    body: Html,
}

/// A new activity being written in the dialog.
pub(crate) struct Dialog {
    clock: Clock,
    pub kind: Shape,
    values: BTreeMap<String, String>,
    related: Option<Resolved>,
    query: String,
    hits: Vec<Hit>,
    /// The assignee and their name; the reader when `None`.
    assignee: Option<(i64, String)>,
    /// Readers of the related record see it too.
    shared: bool,
    guests: Vec<Guest>,
    /// Weekly: the days chosen, by code.
    days: Vec<String>,
    /// The tags chosen, by Base Picklists code.
    tags: Vec<String>,
    /// The tag search's query and its hits (`(code, label)`).
    tag_query: String,
    tag_hits: Vec<(String, String)>,
    /// Every tag the tenant offers, for the selected chips' labels.
    tag_choices: Vec<Choice>,
    errors: BTreeMap<String, Vec<String>>,
    notice: String,
    submitted: bool,
    /// How many activities the last save created (a repeating one makes
    /// one per occurrence).
    created: usize,
    /// It edits an existing activity rather than making one.
    editing: bool,
    /// The Starts and Ends the dialog filled in itself, which a change of
    /// kind or status fills in again.
    defaulted: Option<(String, String)>,
    /// The Start and Due the dialog put there itself (a calendar slot, a
    /// draft), which a change of kind does not carry.
    placed: Option<(String, String)>,
    /// The Starts and Ends the dialog put there itself (a calendar slot, a
    /// draft, a task's times carried over), which a change of kind does not
    /// carry.
    placed_span: Option<(String, String)>,
    /// How far after Starts a pre-filled Ends stays; `None` once the person
    /// edits Ends.
    follows: Option<jiff::SignedDuration>,
}

/// The posted field each contract input path refuses.
fn field_of(path: &str) -> &str {
    let key = path.split('.').next().unwrap_or(path);
    match key {
        "assignee_user_id" => "assignee",
        "reminder_minutes" => "reminders",
        "guests" | "company" | "kind" => "notice",
        other => other,
    }
}
fn label_of(field: &str) -> &'static str {
    match field {
        "title" => "Subject",
        "related" => "Related to",
        "due_at" => "Due",
        "start_at" => "Start",
        "priority" => "Priority",
        "starts_at" => "Starts",
        "ends_at" => "Ends",
        "status" => "Status",
        "direction" => "Direction",
        "outcome" => "Outcome",
        "location" => "Location",
        "join_url" => "Join link",
        "meeting_type" => "Meeting type",
        "assignee" => "Assigned to",
        "description" => "Description",
        "internal_notes" => "Internal notes",
        "shared" => "Who can see it",
        "reminders" => "Reminders",
        "reminder_email" => "Email reminders",
        "repeat" | "repeat_every" | "repeat_count" | "repeat_until" => "Repeats",
        _ => "",
    }
}

impl Dialog {
    pub fn new(kind: Shape, related: Option<Resolved>, clock: &Clock) -> Self {
        let mut values = BTreeMap::new();
        values.insert("priority".into(), "medium".into());
        values.insert("status".into(), "held".into());
        values.insert("direction".into(), "outbound".into());
        values.insert("repeat".into(), "none".into());
        values.insert("reminders".into(), reminder_choices::DEFAULT.into());
        values.insert("reminder_email".into(), "default".into());
        values.insert("repeat_every".into(), "1".into());
        values.insert("repeat_end".into(), "count".into());
        values.insert("repeat_count".into(), "10".into());
        let mut dialog = Self {
            clock: clock.clone(),
            kind,
            values,
            related,
            query: String::new(),
            hits: Vec::new(),
            assignee: None,
            shared: false,
            guests: Vec::new(),
            days: Vec::new(),
            tags: Vec::new(),
            tag_query: String::new(),
            tag_hits: Vec::new(),
            tag_choices: Vec::new(),
            errors: BTreeMap::new(),
            notice: String::new(),
            submitted: false,
            created: 0,
            editing: false,
            defaulted: None,
            placed: None,
            placed_span: None,
            follows: None,
        };
        dialog.default_times();
        dialog
    }
    /// Fills Starts and Ends, so a call or meeting saves without typing
    /// two times: a held call is logged as the last 15 minutes (it has
    /// ended), a planned call or a meeting gets the next full hour. A time
    /// the dialog did not fill in itself is kept.
    fn default_times(&mut self) {
        let (starts, ends) = (self.value("starts_at"), self.value("ends_at"));
        let untouched = match &self.defaulted {
            Some((from, to)) => from == starts && to == ends,
            None => false,
        };
        if !untouched && !(starts.is_empty() && ends.is_empty()) {
            return;
        }
        let now = jiff::Timestamp::now();
        let minutes = jiff::SignedDuration::from_mins;
        let (start, end) = match self.kind {
            Shape::Call if self.value("status") == "held" => (now - minutes(15), now),
            Shape::Call | Shape::Meeting => {
                // The next full hour on the reader's own clock.
                let local = now.to_zoned(self.clock.tz());
                let past = i64::from(local.minute()) * 60 + i64::from(local.second());
                let start = now + jiff::SignedDuration::from_secs(3600 - past);
                (start, start + minutes(60))
            }
            Shape::Task | Shape::Note => return,
        };
        let (starts, ends) = (self.clock.local(Some(start)), self.clock.local(Some(end)));
        self.values.insert("starts_at".into(), starts.clone());
        self.values.insert("ends_at".into(), ends.clone());
        self.defaulted = Some((starts, ends));
        self.follows = Some(end.duration_since(start));
    }
    /// Carries the times typed for the kind left behind into the new kind's
    /// own fields: a call or meeting's Starts and Ends become a task's Start
    /// and Due, and back. A note shows no time, so both pairs stay as they
    /// were and a later kind finds them. Times the dialog filled in itself
    /// are not carried.
    fn carry_times(&mut self, from: Shape) {
        let pair = |dialog: &Self, start: &str, end: &str| {
            (dialog.value(start).to_owned(), dialog.value(end).to_owned())
        };
        match from {
            Shape::Call | Shape::Meeting => {
                let (starts, ends) = pair(self, "starts_at", "ends_at");
                let filled = [&self.defaulted, &self.placed_span]
                    .into_iter()
                    .any(|pair| {
                        pair.as_ref()
                            .is_some_and(|(from, to)| *from == starts && *to == ends)
                    });
                if filled || (starts.is_empty() && ends.is_empty()) {
                    return;
                }
                self.values.insert("start_at".into(), starts);
                self.values.insert("due_at".into(), ends);
            }
            Shape::Task => {
                let (start, due) = pair(self, "start_at", "due_at");
                if self
                    .placed
                    .as_ref()
                    .is_some_and(|(from, to)| *from == start && *to == due)
                {
                    return;
                }
                let (starts, ends) = if start.is_empty() || due.is_empty() {
                    // Only one typed: it starts then, and an Ends filled in
                    // here follows Starts an hour later.
                    let at = if start.is_empty() { due } else { start };
                    let Ok(Some(time)) = self.clock.parse(&at) else {
                        return;
                    };
                    let hour = jiff::SignedDuration::from_hours(1);
                    self.follows = Some(hour);
                    (at, self.clock.local(Some(time + hour)))
                } else {
                    self.follows = None;
                    (start, due)
                };
                self.values.insert("starts_at".into(), starts.clone());
                self.values.insert("ends_at".into(), ends.clone());
                self.defaulted = None;
                self.placed_span = Some((starts, ends));
            }
            Shape::Note => {}
        }
    }
    /// The dialog for a slot chosen on the calendar: a call or meeting
    /// starts and ends there (a call in the future is planned, not held), a
    /// task falls due at its start. The slot stays if the kind changes. Ends
    /// stays `follows` after Starts, or put when `None`.
    pub fn at(
        mut self,
        start: jiff::Timestamp,
        end: jiff::Timestamp,
        follows: Option<jiff::SignedDuration>,
    ) -> Self {
        for (key, time) in [("starts_at", start), ("ends_at", end), ("due_at", start)] {
            self.values.insert(key.into(), self.clock.local(Some(time)));
        }
        self.defaulted = None;
        self.placed = Some((
            self.value("start_at").to_owned(),
            self.value("due_at").to_owned(),
        ));
        self.placed_span = Some((
            self.value("starts_at").to_owned(),
            self.value("ends_at").to_owned(),
        ));
        self.follows = follows;
        if start > jiff::Timestamp::now() {
            self.values.insert("status".into(), "planned".into());
        }
        self
    }
    /// Starts the dialog assigned to another account (a slot chosen on
    /// their lane of the shared calendar); `None` leaves it the reader's.
    pub fn assigned(mut self, assignee: Option<(i64, String)>) -> Self {
        self.assignee = assignee;
        self
    }
    /// A dialog opened on a record's Activities panel or its filtered
    /// list: readers of that record see the activity unless the person turns
    /// sharing off. The personal calendar leaves sharing off.
    pub fn on_record(mut self) -> Self {
        self.shared = self.related.is_some();
        self
    }
    /// Starts the dialog with `title` already typed (a compact draft's
    /// title, carried by More options).
    pub fn titled(mut self, title: &str) -> Self {
        self.values.insert("title".into(), title.to_owned());
        self
    }
    /// The field errors of the last refused save, by field key, taken out.
    pub fn take_errors(&mut self) -> BTreeMap<String, Vec<String>> {
        std::mem::take(&mut self.errors)
    }
    /// The last refusal's message when it named no field, taken out.
    pub fn take_notice(&mut self) -> String {
        std::mem::take(&mut self.notice)
    }
    /// What the page says after a save.
    pub fn created_message(&self) -> String {
        let noun = self.kind.label();
        if self.created > 1 {
            format!("{noun} created, repeating {} times.", self.created)
        } else {
            format!("{noun} created.")
        }
    }
    /// The shape of the event this dialog creates.
    pub fn shape(&self) -> Shape {
        self.kind
    }
    fn repeats(&self) -> bool {
        self.kind != Shape::Note
            && self.value("repeat") != "none"
            && !self.value("repeat").is_empty()
    }
    /// The dialog filled from a draft (Mark done and create new's copy).
    pub async fn from_draft(
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        clock: &Clock,
        draft: &Draft,
    ) -> Result<Self> {
        let related = match &draft.related {
            Some(reference) => pages
                .records
                .resolve(db, scope, std::slice::from_ref(reference))
                .await?
                .into_iter()
                .next(),
            None => None,
        };
        let mut dialog = Self::new(draft.shape(), related, clock);
        let mut put = |key: &str, value: String| {
            dialog.values.insert(key.into(), value);
        };
        put("title", draft.title.clone());
        put("description", draft.description.clone().unwrap_or_default());
        put(
            "internal_notes",
            draft.internal_notes.clone().unwrap_or_default(),
        );
        put("due_at", clock.local(draft.due_at));
        put("start_at", clock.local(draft.start_at));
        put("starts_at", clock.local(draft.starts_at));
        put("ends_at", clock.local(draft.ends_at));
        put("outcome", String::new());
        put("location", draft.location.clone().unwrap_or_default());
        put("join_url", draft.join_url.clone().unwrap_or_default());
        put(
            "meeting_type",
            draft.meeting_type.clone().unwrap_or_default(),
        );
        if let Some(priority) = draft.priority {
            put("priority", priority.code().into());
        }
        if let Some(direction) = draft.direction {
            put("direction", direction.code().into());
        }
        // A follow-up call is planned.
        put("status", "planned".into());
        dialog.defaulted = None;
        dialog.placed = Some((
            dialog.value("start_at").to_owned(),
            dialog.value("due_at").to_owned(),
        ));
        dialog.placed_span = Some((
            dialog.value("starts_at").to_owned(),
            dialog.value("ends_at").to_owned(),
        ));
        dialog.follows = draft
            .starts_at
            .zip(draft.ends_at)
            .map(|(start, end)| end.duration_since(start));
        if let Some(user) = draft.assignee.filter(|user| *user != scope.user()) {
            let names = pages.names(db, scope, &[user]).await?;
            dialog.assignee = Some((user, names.get(&user).cloned().unwrap_or_default()));
        }
        dialog.shared = draft.shared;
        dialog.guests = draft.guests.clone();
        dialog.tags = draft.tags.clone();
        dialog.tag_vocabulary(db, pages, scope).await?;
        Ok(dialog)
    }
    /// Reads the tenant's tag vocabulary once, so each chip shows the label
    /// the Tag filter shows ("Note"), not its stored code ("note").
    async fn tag_vocabulary(&mut self, db: &mut Db, pages: &Pages, scope: &Scope) -> Result<()> {
        if self.tag_choices.is_empty() {
            let connection = db.get().await?;
            self.tag_choices = pages
                .picklists
                .choices(&**connection, scope, crate::TAGS, None)
                .await?;
        }
        Ok(())
    }
    /// The one event every event form submits: the kind chosen in it decides
    /// which create contract the page calls.
    pub const SUBMIT: &'static str = "save_event";

    pub fn submit_event(&self) -> &'static str {
        Self::SUBMIT
    }
    fn contract(&self) -> &'static str {
        "core.activity.create"
    }
    fn value(&self, key: &str) -> &str {
        self.values.get(key).map_or("", String::as_str)
    }
    /// The heading follows the kind. One editor still saves every kind.
    fn dialog_title(&self) -> &'static str {
        if self.editing {
            return "Edit the event";
        }
        match self.kind {
            Shape::Call => "Log a call",
            Shape::Meeting => "New meeting",
            Shape::Task => "New task",
            Shape::Note => "New note",
        }
    }
    /// Who the box says will see it: the related record's name when sharing
    /// is on, and the people taking part when it is off.
    fn audience(&self) -> String {
        match &self.related {
            Some(record) if self.shared => {
                match record.label.as_deref().filter(|name| !name.is_empty()) {
                    Some(name) => format!("Everyone who can see {name} sees this"),
                    None => "Everyone who can see the related record sees this".to_owned(),
                }
            }
            _ => "Only you, the assignee and guests see this".to_owned(),
        }
    }

    /// Acknowledges queued draft events that arrive after the dialog closes.
    /// Returns `false` for names outside the draft event vocabulary.
    pub async fn event(
        dialog: &mut Option<Self>,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        credential: &str,
        name: &str,
        value: &Value,
    ) -> Result<bool> {
        enum DraftEvent {
            Change,
            SearchTags,
            PickTag,
            RemoveTag,
            CreateTag,
            PickRelated,
            ClearRelated,
        }

        let event = match name {
            "activity_change" => DraftEvent::Change,
            "tag_search" => DraftEvent::SearchTags,
            "tag_pick" => DraftEvent::PickTag,
            "tag_remove" => DraftEvent::RemoveTag,
            "tag_create" => DraftEvent::CreateTag,
            PICK_RELATED => DraftEvent::PickRelated,
            CLEAR_RELATED => DraftEvent::ClearRelated,
            _ => return Ok(false),
        };
        let Some(dialog) = dialog else {
            return Ok(true);
        };
        dialog.tag_vocabulary(db, pages, scope).await?;
        match event {
            DraftEvent::Change => dialog.read(db, pages, scope, value).await?,
            DraftEvent::SearchTags => {
                let query: String = value["query"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .chars()
                    .take(100)
                    .collect();
                let connection = db.get().await?;
                let client = &**connection;
                dialog.tag_hits = pages
                    .picklists
                    .choices(client, scope, crate::TAGS, None)
                    .await?
                    .into_iter()
                    .filter(|choice| {
                        query.is_empty()
                            || choice.label.to_lowercase().contains(&query.to_lowercase())
                            || choice.value.to_lowercase().contains(&query.to_lowercase())
                    })
                    .take(20)
                    .map(|choice| (choice.value, choice.label))
                    .collect();
                dialog.tag_query = query;
            }
            DraftEvent::PickTag | DraftEvent::RemoveTag => {
                let code: String = value["value"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(64)
                    .collect();
                if let Some(at) = dialog.tags.iter().position(|tag| *tag == code) {
                    dialog.tags.remove(at);
                } else if matches!(event, DraftEvent::PickTag)
                    && dialog.tags.len() < crate::model::MAX_TAGS
                    && crate::Shape::parse(&code).is_none()
                {
                    dialog.tags.push(code);
                }
            }
            DraftEvent::CreateTag => {
                // One value in the tenant's list, through the Picklists
                // contract: the code is the lower-cased label, made safe.
                // The multi-select sends what was typed as `query`.
                let label: String = value["query"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .chars()
                    .take(60)
                    .collect();
                let code: String = label
                    .to_lowercase()
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                    .collect::<String>()
                    .trim_matches('-')
                    .split('-')
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join("-");
                if label.is_empty() || code.is_empty() {
                    return Ok(true);
                }
                let call = pages.call(
                    scope,
                    credential,
                    "tag_create",
                    "base.picklists.value.create",
                );
                match pages
                    .contracts
                    .submit(
                        db,
                        &call,
                        serde_json::json!({"list": crate::TAGS, "code": code, "label": label}),
                    )
                    .await
                {
                    Ok(_) => {
                        if !dialog.tags.contains(&code)
                            && dialog.tags.len() < crate::model::MAX_TAGS
                            && crate::Shape::parse(&code).is_none()
                        {
                            dialog.tags.push(code.clone());
                        }
                        let connection = db.get().await?;
                        dialog.tag_choices = pages
                            .picklists
                            .choices(&**connection, scope, crate::TAGS, None)
                            .await?;
                        dialog.errors.remove("tags");
                    }
                    Err(error) => {
                        let message =
                            match refusal(error, "add a tag", "The tag was not added. Try again.")?
                            {
                                Refusal::Message(message) => message,
                                Refusal::Fields(fields) => fields
                                    .iter()
                                    .map(|(field, messages)| {
                                        let label = if field == "code" {
                                            format!("The tag “{label}”")
                                        } else {
                                            "The tag".to_owned()
                                        };
                                        messages
                                            .iter()
                                            .map(|message| error_sentence(&label, message))
                                            .collect::<Vec<_>>()
                                            .join(" ")
                                    })
                                    .collect::<Vec<_>>()
                                    .join(" "),
                            };
                        dialog
                            .errors
                            .entry("tags".into())
                            .or_default()
                            .push(message);
                    }
                }
            }
            DraftEvent::PickRelated => {
                let (kind, id) = value["record"]
                    .as_str()
                    .and_then(|v| v.split_once(':'))
                    .ok_or(Error::Invalid)?;
                dialog.related = pages
                    .records
                    .resolve(db, scope, &[Reference::new(kind, id)])
                    .await?
                    .into_iter()
                    .next();
                dialog.errors.remove("related");
                dialog.hits.clear();
                dialog.query.clear();
            }
            DraftEvent::ClearRelated => {
                dialog.related = None;
                dialog.shared = false;
                dialog.hits.clear();
                dialog.query.clear();
            }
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
        let form = params::form_values_checked(value, FORM, LIMIT).map_err(Error::refused)?;
        let before = (self.kind, self.value("status") == "held");
        if let Some(kind) = form.get("kind").and_then(|kind| Shape::parse(kind)) {
            if kind != self.kind {
                self.kind = kind;
                if kind == Shape::Task {
                    self.values.insert("priority".into(), "medium".into());
                }
            }
        }
        // The browser may submit the old rendering while a preceding change
        // has already recomputed its defaults. Compare with that rendering,
        // not the newer server state.
        let starts_filled = form.get("starts_filled");
        let ends_filled = form.get("ends_filled");
        let starts = form.get("starts_at");
        let ends = form.get("ends_at");
        let starts_untouched = starts.zip(starts_filled).is_some_and(|(a, b)| a == b);
        let ends_untouched =
            ends.zip(ends_filled).is_some_and(|(a, b)| a == b) && value.get("ends_typed").is_none();
        for key in [
            "title",
            "due_at",
            "start_at",
            "priority",
            "starts_at",
            "ends_at",
            "status",
            "direction",
            "outcome",
            "location",
            "join_url",
            "meeting_type",
            "description",
            "internal_notes",
            "repeat",
            "repeat_every",
            "repeat_end",
            "repeat_count",
            "repeat_until",
            "repeat_working",
            "reminders",
            "reminder_email",
        ] {
            if let Some(v) = form.get(key) {
                let stale_default = match key {
                    "starts_at" => {
                        starts_untouched
                            && self
                                .defaulted
                                .as_ref()
                                .is_some_and(|(start, _)| start != v && start == self.value(key))
                    }
                    "ends_at" => {
                        ends_untouched
                            && self
                                .defaulted
                                .as_ref()
                                .is_some_and(|(_, end)| end != v && end == self.value(key))
                    }
                    _ => false,
                };
                if !stale_default {
                    self.values.insert(key.into(), v.clone());
                }
            }
        }
        // The browser marks an Ends the person edited.
        if value.get("ends_typed").is_some() {
            if let Some((_, end)) = &mut self.defaulted {
                end.clear();
            }
            self.follows = None;
        }
        // After the posted values, which still carry the old times.
        if before.0 != self.kind {
            self.carry_times(before.0);
        }
        if before != (self.kind, self.value("status") == "held") {
            self.default_times();
        }
        // The tags post as an array of codes, like the weekly days.
        if let Some(codes) = value.get("tags").and_then(Value::as_array) {
            self.tags = codes
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
        }
        // "What it is" owns the shape tag; the tag box holds the rest.
        self.tags
            .retain(|code| Shape::parse(code).is_none() || code == self.kind.code());
        if !self.tags.iter().any(|code| code == self.kind.code()) {
            self.tags.insert(0, self.kind.code().into());
        }
        // The weekly days come as an array (MultiSelect includes an empty
        // hidden sentinel); absent or empty is none chosen.
        if form.contains_key("repeat") && self.value("repeat") == "weekly" {
            self.days = value
                .get(DAYS)
                .and_then(Value::as_array)
                .map(|days| {
                    days.iter()
                        .filter_map(Value::as_str)
                        .filter(|day| !day.is_empty() && crate::weekday(day).is_some())
                        .map(str::to_owned)
                        .take(7)
                        .collect()
                })
                .unwrap_or_default();
        }
        if form.get("assignee").map(String::as_str) == Some("me") {
            self.assignee = None;
        }
        if let Some(shared) = form.get("shared") {
            self.shared = shared == "true";
        }
        let query = form.get("related_search").cloned().unwrap_or_default();
        if query != self.query {
            self.query = query.chars().take(100).collect();
            self.hits = if self.query.trim().is_empty() {
                Vec::new()
            } else {
                pages
                    .records
                    .search(
                        db,
                        scope,
                        &super::related_kinds(&pages.records),
                        &self.query,
                    )
                    .await?
            };
        }
        if self.submitted {
            self.errors.clear();
        }
        Ok(())
    }

    /// The contract input, or the fields the dialog refuses before asking.
    fn input(&mut self) -> Option<Value> {
        let mut errors: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut time = |key: &str| match self.clock.parse(self.value(key)) {
            Ok(time) => time.map(|t| t.to_string()),
            Err(()) => {
                errors
                    .entry(key.into())
                    .or_default()
                    .push("is not a date and time".into());
                None
            }
        };
        let mut input = json!({"title": self.value("title")});
        match self.kind {
            Shape::Task => {
                for key in ["due_at", "start_at"] {
                    if let Some(at) = time(key) {
                        input[key] = json!(at);
                    }
                }
                input["priority"] = json!(self.value("priority"));
            }
            Shape::Call => {
                for key in ["starts_at", "ends_at"] {
                    match time(key) {
                        Some(at) => input[key] = json!(at),
                        None => input[key] = json!(""),
                    }
                }
                input["status"] = json!(self.value("status"));
                input["direction"] = json!(self.value("direction"));
                if !self.value("outcome").trim().is_empty() {
                    input["outcome"] = json!(self.value("outcome"));
                }
            }
            Shape::Meeting => {
                for key in ["starts_at", "ends_at"] {
                    match time(key) {
                        Some(at) => input[key] = json!(at),
                        None => input[key] = json!(""),
                    }
                }
                for key in ["location", "join_url", "meeting_type"] {
                    if !self.value(key).trim().is_empty() {
                        input[key] = json!(self.value(key));
                    }
                }
            }
            Shape::Note => {}
        }
        for key in ["description", "internal_notes"] {
            if !self.value(key).trim().is_empty()
                && (key == "description" || self.kind != Shape::Note)
            {
                input[key] = json!(self.value(key));
            }
        }
        if self.kind != Shape::Note {
            if let Some(minutes) = reminder_choices::parse(self.value("reminders")).flatten() {
                input["reminder_minutes"] = json!(minutes);
            }
            if let Some(email) =
                reminder_choices::parse_email(self.value("reminder_email")).flatten()
            {
                input["reminder_email"] = json!(email);
            }
        }
        if let Some(related) = &self.related {
            input["related"] = json!({"kind": related.reference.kind, "id": related.id});
        }
        if let Some((user, _)) = &self.assignee {
            input["assignee_user_id"] = json!(user);
        }
        // Always the box's answer: a note's contract default is shared.
        input["shared"] = json!(self.shared && self.related.is_some());
        if !self.tags.is_empty() {
            input["tags"] = json!(self.tags);
        }
        if self.repeats() {
            let mut repeat = json!({
                "frequency": self.value("repeat"),
                "timezone": self.clock.zone,
                "working_days_only": self.value("repeat_working") == "true",
            });
            match self.value("repeat_every").trim().parse::<i64>() {
                Ok(every) => repeat["every"] = json!(every),
                Err(_) => errors
                    .entry("repeat_every".into())
                    .or_default()
                    .push("must say how many days, weeks or months apart".into()),
            }
            if self.value("repeat") == "weekly" && !self.days.is_empty() {
                repeat["weekdays"] = json!(self.days);
            }
            if self.value("repeat_end") == "until" {
                match self
                    .value("repeat_until")
                    .trim()
                    .parse::<jiff::civil::Date>()
                {
                    Ok(until) => repeat["until"] = json!(until.to_string()),
                    Err(_) => errors
                        .entry("repeat_until".into())
                        .or_default()
                        .push("needs the last date".into()),
                }
            } else {
                match self.value("repeat_count").trim().parse::<i64>() {
                    Ok(count) => repeat["count"] = json!(count),
                    Err(_) => errors
                        .entry("repeat_count".into())
                        .or_default()
                        .push("needs the number of times".into()),
                }
            }
            input["repeat"] = repeat;
        }
        if !self.guests.is_empty() {
            input["guests"] = json!(self
                .guests
                .iter()
                .map(|g| match g {
                    Guest::User(id) => json!({"user_id": id}),
                    Guest::Person(id) => json!({"person_id": id.get()}),
                    Guest::Address { email, related } =>
                        json!({"email": email, "related": related}),
                })
                .collect::<Vec<_>>());
        }
        if errors.is_empty() {
            Some(input)
        } else {
            self.errors = errors;
            None
        }
    }

    /// Saves through the kind's contract. `Some` is the new activity's id.
    pub async fn submit(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<Option<i64>> {
        self.read(db, pages, scope, value).await?;
        self.submitted = true;
        self.errors.clear();
        self.notice.clear();
        let Some(input) = self.input() else {
            return Ok(None);
        };
        let event = self.submit_event();
        let call = pages.call(scope, credential, event, self.contract());
        match pages.contracts.submit(db, &call, input).await {
            Ok(result) => {
                self.created = result["result"]["occurrences"]
                    .as_array()
                    .map_or(1, Vec::len);
                Ok(result["result"]["id"].as_i64())
            }
            Err(error) => {
                match refusal(
                    error,
                    "create activities",
                    "The activity was not saved. Try again.",
                )? {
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
                Ok(None)
            }
        }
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
                                match key {
                                    "title" => "subject",
                                    "assignee" => "assignee_user_id",
                                    "outcome" => "call_outcome",
                                    _ => key,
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
        prefix: &str,
        key: &str,
        label: &str,
    ) -> Field {
        Field::in_form(FORM, key)
            .id(format!("{prefix}-{}", key.replace('_', "-")))
            .grid_field(format!(
                "activities.{}",
                match key {
                    "title" => "subject",
                    "assignee" => "assignee_user_id",
                    "outcome" => "call_outcome",
                    _ => key,
                }
            ))
            .label(label)
            .value(self.value(key))
            .errors(self.sentences(words, key))
            .attr("data-debounce", "300")
    }

    /// How it repeats: the frequency, how far apart, the weekly days, when
    /// it ends and whether only working days count.
    fn repeat_fields(&self, words: &bilibi_grid::RecordWords, prefix: &str) -> Result<Html> {
        let mut out = render(
            self.field(words, prefix, "repeat", "Repeats")
                .kind(InputKind::Select)
                .options(choices(&[
                    ("Does not repeat", "none"),
                    ("Daily", "daily"),
                    ("Weekly", "weekly"),
                    ("Monthly", "monthly"),
                ])),
        )?;
        if !self.repeats() {
            return Ok(out);
        }
        let unit = match self.value("repeat") {
            "daily" => "days",
            "weekly" => "weeks",
            _ => "months",
        };
        out.push(&render(
            self.field(words, prefix, "repeat_every", "Every")
                .kind(InputKind::Number)
                .attr("min", "1")
                .attr("max", "99")
                .hint(format!("How many {unit} apart.")),
        )?);
        if self.value("repeat") == "weekly" {
            out.push(&render(
                MultiSelect::new(format!("{prefix}-repeat-days"), DAYS)
                    .label("On")
                    .values(self.days.clone())
                    .options(choices(
                        &crate::WEEKDAYS
                            .iter()
                            .map(|(_, code, label)| (*label, *code))
                            .collect::<Vec<_>>(),
                    ))
                    .wrap_chips()
                    .hint("None chosen: the day it starts on."),
            )?);
        }
        out.push(&render(
            self.field(words, prefix, "repeat_end", "Ends")
                .kind(InputKind::Select)
                .options(choices(&[
                    ("After a number of times", "count"),
                    ("On a date", "until"),
                ])),
        )?);
        if self.value("repeat_end") == "until" {
            out.push(&render(
                self.field(words, prefix, "repeat_until", "Last date")
                    .kind(InputKind::Date)
                    .required(),
            )?);
        } else {
            out.push(&render(
                self.field(words, prefix, "repeat_count", "Times")
                    .kind(InputKind::Number)
                    .attr("min", "1")
                    .attr("max", &crate::MAX_OCCURRENCES.to_string())
                    .required(),
            )?);
        }
        out.push(&render(
            Field::in_form(FORM, "repeat_working")
                .id(format!("{prefix}-repeat-working"))
                .label("Working days only")
                .kind(InputKind::Switch)
                .value(if self.value("repeat_working") == "true" {
                    "true"
                } else {
                    "false"
                })
                .hint("Skips rest days, days off and holidays in the company work calendar."),
        )?);
        Ok(out)
    }

    /// The dialog: its fields for the kind, the related-record picker, and
    /// Cancel and Save.
    pub fn render(
        &self,
        pages: &Pages,
        scope: &Scope,
        words: &bilibi_grid::RecordWords,
        prefix: &str,
        cancel_event: &str,
        framed: bool,
    ) -> Result<Html> {
        // The tag vocabulary for the chips already chosen (read by the
        // dialog's first event); a code it lacks shows as itself.
        let tag_choices = &self.tag_choices;
        let mut subject = self
            .field(words, prefix, "title", "Subject")
            .required()
            .attr("maxlength", "160");
        subject.attrs.autofocus = true;
        let mut fields = vec![subject];
        let zone = self.clock.hint();
        // One field order for every event, whatever it is: what it is, when
        // it is, and the rest behind Details. The kind only decides which
        // contract saves it and which fields it can fill.
        fields.push(
            self.field(words, prefix, "kind", "What it is")
                .kind(InputKind::Select)
                .value(self.kind.code())
                .options(choices(&[
                    ("A meeting", "meeting"),
                    ("A call", "call"),
                    ("A task", "task"),
                    ("A note", "note"),
                ])),
        );
        // When it is: a call or meeting starts and ends, a task falls due
        // and may have a start, a note has no time. A time field the kind
        // cannot save is not shown, so nothing typed is dropped; a change of
        // kind carries the typed times into the new kind's fields.
        match self.kind {
            Shape::Call | Shape::Meeting => {
                fields.push(
                    self.field(words, prefix, "starts_at", "Starts")
                        .kind(InputKind::DatetimeLocal)
                        .required()
                        .hint(&zone),
                );
                let mut ends = self
                    .field(words, prefix, "ends_at", "Ends")
                    .kind(InputKind::DatetimeLocal)
                    .required()
                    .attr("data-edited-marker", "ends_typed");
                if let Some(length) = self.follows {
                    ends = ends
                        .attr("data-follows", "activity[starts_at]")
                        .attr("data-follows-minutes", &length.as_mins().to_string());
                }
                fields.push(ends);
            }
            Shape::Task => {
                fields.push(
                    self.field(words, prefix, "due_at", "Due")
                        .kind(InputKind::DatetimeLocal)
                        .hint(&zone),
                );
                fields.push(
                    self.field(words, prefix, "start_at", "Start")
                        .kind(InputKind::DatetimeLocal),
                );
            }
            Shape::Note => {}
        }
        if matches!(self.kind, Shape::Call | Shape::Meeting) && self.follows.is_some() {
            for key in ["starts", "ends"] {
                fields.push(
                    Field::in_form(FORM, &format!("{key}_filled"))
                        .id(format!("{prefix}-{key}-filled"))
                        .kind(InputKind::Hidden)
                        .attr("data-filled-value", "")
                        .value(self.value(&format!("{key}_at"))),
                );
            }
        }
        let mut folded = Html::EMPTY;
        if self.kind == Shape::Task {
            folded.push(&render(
                self.field(words, prefix, "priority", "Priority")
                    .kind(InputKind::Select)
                    .options(choices(
                        &Priority::ALL
                            .iter()
                            .map(|p| (p.label(), p.code()))
                            .collect::<Vec<_>>(),
                    )),
            )?);
        }
        if self.kind == Shape::Call {
            folded.push(&render(
                self.field(words, prefix, "status", "Status")
                    .kind(InputKind::Select)
                    .options(choices(&[("Held", "held"), ("Planned", "planned")])),
            )?);
            folded.push(&render(
                self.field(words, prefix, "direction", "Direction")
                    .kind(InputKind::Select)
                    .options(choices(&[("Outbound", "outbound"), ("Inbound", "inbound")])),
            )?);
            folded.push(&render(
                self.field(words, prefix, "outcome", "Outcome")
                    .attr("maxlength", "100"),
            )?);
        }
        if self.kind == Shape::Meeting {
            folded.push(&render(
                self.field(words, prefix, "location", "Location")
                    .attr("maxlength", "255"),
            )?);
            folded.push(&render(
                self.field(words, prefix, "join_url", "Join link")
                    .kind(InputKind::Url)
                    .attr("maxlength", "2000")
                    .hint("An https:// link to the video call, if there is one."),
            )?);
            folded.push(&render(
                self.field(words, prefix, "meeting_type", "Meeting type")
                    .attr("maxlength", "100"),
            )?);
        }
        if self.kind != Shape::Note {
            folded.push(&self.repeat_fields(words, prefix)?);
            let options = reminder_choices::options(None, "Default");
            folded.push(&render(
                self.field(words, prefix, "reminders", "Reminders")
                    .kind(InputKind::Select)
                    .options(choices(
                        &options
                            .iter()
                            .map(|(l, v)| (l.as_str(), v.as_str()))
                            .collect::<Vec<_>>(),
                    ))
                    .hint("Change your default reminder in My settings under Calendar."),
            )?);
            folded.push(&render(
                self.field(words, prefix, "reminder_email", "Email reminders")
                    .kind(InputKind::Select)
                    .options(choices(reminder_choices::EMAIL))
                    .hint("Emails the assignee, and guests without an account who were sent the invitation."),
            )?);
            let mut assignees = vec![(scope.user_name.as_str(), "me".to_owned())];
            if let Some((user, name)) = &self.assignee {
                assignees.insert(0, (name.as_str(), user.to_string()));
            }
            folded.push(&render(
                Field::in_form(FORM, "assignee")
                    .id(format!("{prefix}-assignee"))
                    .label(words.field("assignee_user_id", "Assigned to"))
                    .kind(InputKind::Select)
                    .value(
                        self.assignee
                            .as_ref()
                            .map_or("me".to_owned(), |(user, _)| user.to_string()),
                    )
                    .options(choices(&assignees))
                    .errors(self.sentences(words, "assignee")),
            )?);
        }
        fields.push(
            self.field(words, prefix, "description", "Description")
                .kind(InputKind::Textarea)
                .attr("rows", "3"),
        );
        if self.kind != Shape::Note {
            fields.push(
                self.field(words, prefix, "internal_notes", "Internal notes")
                    .kind(InputKind::Textarea)
                    .attr("rows", "2")
                    .hint("Never sent to guests."),
            );
        }
        let mut body = Html::EMPTY;
        if self.submitted && !self.errors.is_empty() {
            let mut summary = ErrorSummary::new(format!("{prefix}-errors"));
            for (key, messages) in &self.errors {
                for message in messages {
                    summary.push(
                        format!("{prefix}-{}", key.replace('_', "-")),
                        error_sentence(
                            words.field(
                                match key.as_str() {
                                    "title" => "subject",
                                    "assignee" => "assignee_user_id",
                                    "outcome" => "call_outcome",
                                    _ => key.as_str(),
                                },
                                label_of(key),
                            ),
                            message,
                        ),
                    );
                }
            }
            body.push(&render(summary)?);
        }
        if !self.notice.is_empty() {
            body.push(&render(Alert {
                kind: StatusKind::Error,
                id: &format!("{prefix}-notice"),
                body: Html::text(&self.notice),
                ..Alert::default()
            })?);
        }
        for field in fields {
            body.push(&render(field)?);
        }
        if !folded.is_empty() {
            let summary = match self.kind {
                Shape::Task => "Priority, repeats, reminders and assignee.",
                Shape::Call => "Status, direction, outcome, repeats, reminders and assignee.",
                Shape::Meeting => {
                    "Location, join link, meeting type, repeats, reminders and assignee."
                }
                Shape::Note => "",
            };
            body.push(&render(Fold {
                id: &format!("{prefix}-details"),
                title: "Details",
                summary,
                open: !self.errors.is_empty(),
                body: folded,
            })?);
        }
        let selected = self.related.as_ref().map(|r| {
            (
                format!("{}:{}", r.reference.kind, r.id),
                r.pill(format!("{prefix}-related-pill"), framed),
            )
        });
        body.push(&render(RecordPicker::new(
            &format!("{prefix}-related"),
            FORM,
            "related",
            words.field("related_id", "Related to"),
            &self.query,
            &pages.records.picker_hits(&self.hits),
            selected
                .as_ref()
                .map(|(value, pill)| (value.as_str(), pill.clone())),
            (PICK_RELATED, CLEAR_RELATED),
            self.sentences(words, "related"),
        ))?);
        // Tags: the tenant's own vocabulary, searched and chosen from it, or
        // added to it in place by someone who may change the list.
        let selected: Vec<Choice> = self
            .tags
            .iter()
            .map(|code| {
                let label = tag_choices
                    .iter()
                    .find(|choice| choice.value == *code)
                    .map(|choice| choice.label.clone())
                    .unwrap_or_else(|| code.clone());
                Choice::new(label, code.clone())
            })
            .collect();
        let results: Vec<Choice> = self
            .tag_hits
            .iter()
            .filter(|(code, _)| !self.tags.contains(code) && crate::Shape::parse(code).is_none())
            .map(|(code, label)| Choice::new(label.clone(), code.clone()))
            .collect();
        let mut tags = MultiSelect::new(format!("{prefix}-tags"), "tags")
            .label("Tags")
            .server_search("tag_search", "tag_pick", "tag_remove")
            .query(&self.tag_query)
            .selected(selected)
            .results(results)
            .wrap_chips();
        if !self.tag_query.is_empty() {
            tags = tags.create(format!("Add “{}”", self.tag_query.trim()), "tag_create");
        }
        body.push(&render(tags)?);
        if let Some(messages) = self.errors.get("tags") {
            let mut listed = Html::EMPTY;
            for message in messages {
                if !listed.is_empty() {
                    listed.push(&Html::text(" "));
                }
                listed.push(&Html::text(&error_sentence("Tags", message)));
            }
            body.push(
                &Html::render(&Alert {
                    kind: StatusKind::Error,
                    id: &format!("{prefix}-tags-error"),
                    body: listed,
                    ..Alert::default()
                })
                .map_err(|_| Error::Internal)?,
            );
        }

        let audience = self.audience();
        let mut sharing = Field::in_form(FORM, "shared")
            .id(format!("{prefix}-shared"))
            .label(words.field("shared", &audience))
            .kind(InputKind::Switch)
            .value(if self.shared { "true" } else { "false" })
            .errors(self.sentences(words, "shared"));
        if self.related.is_none() {
            sharing = sharing.disabled();
        }
        body.push(&render(sharing)?);
        if !self.guests.is_empty() {
            body.push(&Html::text(&format!(
                "{} guest{} from the closed activity will be invited again.",
                self.guests.len(),
                if self.guests.len() == 1 { "" } else { "s" }
            )));
        }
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
            body: Html::text("Save"),
            ..Button::default()
        })?);
        let form = render(FormView {
            id: &format!("{prefix}-form"),
            submit: self.submit_event(),
            actions,
            body,
        })?;
        let title = self.dialog_title();
        render(Modal {
            id: &format!("{prefix}-modal"),
            title,
            cancel_event,
            width: ModalWidth::Wide,
            body: form,
            ..Modal::default()
        })
    }
}
