//! Shared chronological history. The owner authorizes the read and supplies
//! display-ready text, including masked sensitive values.
use askama::Template;
use jiff::{tz::TimeZone, Timestamp};

use crate::{Button, EmptyState};

/// The outline and symbol tell the same story as the status text.
#[derive(Clone, Copy, Debug, Default)]
pub enum Circle {
    Done,
    Rejected,
    Step(usize),
    Attention,
    #[default]
    Neutral,
    Edit,
    Created,
}

impl Circle {
    fn tone(self) -> &'static str {
        match self {
            Self::Done => "text-success",
            Self::Rejected => "text-danger",
            Self::Attention => "text-warning-ink",
            Self::Step(_) => "text-info-ink",
            _ => "text-ink-muted",
        }
    }

    fn label(self) -> String {
        match self {
            Self::Done => "Done".into(),
            Self::Rejected => "Rejected or failed".into(),
            Self::Step(number) => format!("Step {number}"),
            Self::Attention => "Needs attention".into(),
            Self::Neutral => "Recorded".into(),
            Self::Edit => "Edited".into(),
            Self::Created => "Created".into(),
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::Done => "check",
            Self::Rejected => "x-mark",
            Self::Edit => "pencil",
            Self::Created => "plus",
            _ => "",
        }
    }
}

#[derive(Default)]
pub struct Person {
    pub name: String,
    pub position: Option<String>,
    pub department: Option<String>,
}

impl Person {
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    /// A missing handle on an older fact still identifies the actor as AI.
    pub fn ai(handle: Option<&str>) -> Self {
        Self::named(match handle.filter(|handle| !handle.is_empty()) {
            Some(handle) => format!("AI@{handle}"),
            None => "AI".into(),
        })
    }
}

/// Use the same label that the record page uses for the field. Only supply
/// values that this reader may see. Mask sensitive values before constructing
/// a row so they never reach the browser.
pub struct Change {
    pub field: String,
    pub from: String,
    pub to: String,
}

pub enum Details {
    /// A local URL to an authorized details page or a page fragment.
    Link(String),
    /// A display ID and optional, already-authorized label/value pairs.
    Inline {
        id: String,
        facts: Vec<(String, String)>,
    },
}

pub struct Event<'a> {
    /// Unique DOM ID within the page, stable across live refreshes.
    pub id: String,
    pub when: Timestamp,
    pub circle: Circle,
    pub status: String,
    pub person: Person,
    pub tags: Vec<String>,
    pub comment: Option<String>,
    pub changes: Vec<Change>,
    /// A plain reason in quiet amber. Use `action` for an available recovery.
    pub failure: Option<String>,
    /// An owner-authorized link or live button, for example Retry.
    pub action: Option<Button<'a>>,
    pub details: Option<Details>,
}

impl Event<'_> {
    pub fn new(id: impl Into<String>, when: Timestamp, status: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            when,
            circle: Circle::Neutral,
            status: status.into(),
            person: Person::default(),
            tags: Vec::new(),
            comment: None,
            changes: Vec::new(),
            failure: None,
            action: None,
            details: None,
        }
    }
}

struct Moment {
    date: String,
    clock: String,
    exact: String,
}

impl Moment {
    fn new(at: Timestamp, zone: TimeZone) -> Self {
        let at = at.to_zoned(zone);
        Self {
            date: at.strftime("%-d %b %Y").to_string(),
            clock: at.strftime("%H:%M").to_string(),
            exact: at.strftime("%-d %b %Y, %H:%M:%S %Z").to_string(),
        }
    }
}

struct Entry<'a> {
    event: Event<'a>,
    company: Moment,
    utc: Moment,
}

impl Entry<'_> {
    fn moment(&self, mode: &str) -> &Moment {
        if mode == "utc" {
            &self.utc
        } else {
            &self.company
        }
    }
}

/// Render through `Html::render`. Supply events in chronological or reverse
/// chronological order. Consecutive entries on the same displayed day share
/// a heading. The list follows the shell's Company, UTC and Local modes.
#[derive(Template)]
#[template(path = "history.html")]
pub struct History<'a> {
    id: &'a str,
    label: &'a str,
    mode: &'a str,
    entries: Vec<Entry<'a>>,
    empty: Option<EmptyState>,
}

impl<'a> History<'a> {
    /// Pass the company zone and mode from the page's display context.
    pub fn new(
        id: &'a str,
        label: &'a str,
        events: Vec<Event<'a>>,
        company_zone: &str,
        mode: &'a str,
    ) -> Self {
        let company_zone = TimeZone::get(company_zone).unwrap_or(TimeZone::UTC);
        let entries = events
            .into_iter()
            .map(|event| Entry {
                company: Moment::new(event.when, company_zone.clone()),
                utc: Moment::new(event.when, TimeZone::UTC),
                event,
            })
            .collect();
        Self {
            id,
            label,
            mode,
            entries,
            empty: None,
        }
    }

    pub fn empty(mut self, empty: EmptyState) -> Self {
        self.empty = Some(empty);
        self
    }

    fn starts_day(&self, &index: &usize) -> bool {
        index == 0
            || self.entries[index - 1].moment(self.mode).date
                != self.entries[index].moment(self.mode).date
    }
}
