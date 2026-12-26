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

/// A change whose sides have already been formatted by the record owner,
/// for example as a zone-aware time or a restricted marker.
pub enum Diff {
    Values { from: crate::Html, to: crate::Html },
    Restricted(crate::Html),
}

pub struct RecordChange {
    pub field: String,
    pub diff: Diff,
}

/// Record history can name the affected record and fold creation details.
/// Use the same field labels as the record page and supply authorized values.
pub struct RecordEvent<'a> {
    pub event: Event<'a>,
    pub title: String,
    pub changes: Vec<RecordChange>,
    pub collapsed: bool,
}

/// A display ID and optional, already-authorized label/value pairs, disclosed
/// under the entry.
pub struct Details {
    pub id: String,
    pub facts: Vec<(String, String)>,
}

/// A file attached to an entry. Only supply files this reader may open; the
/// name is escaped and the download route behind `href` authorizes again.
pub struct FileLink {
    pub name: String,
    pub href: String,
    /// Size in bytes, when the owner knows it.
    pub size: Option<u64>,
}

impl FileLink {
    fn size_label(&self) -> Option<String> {
        self.size.map(crate::file_size)
    }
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
    /// Listed with the entry, also when a record entry's fields are folded.
    pub files: Vec<FileLink>,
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
            files: Vec::new(),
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
    title: String,
    record_changes: Vec<RecordChange>,
    collapsed: bool,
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
        let records = events.into_iter().map(|event| RecordEvent {
            event,
            title: String::new(),
            changes: Vec::new(),
            collapsed: false,
        });
        Self::records(id, label, records, company_zone, mode)
    }

    pub fn records(
        id: &'a str,
        label: &'a str,
        events: impl IntoIterator<Item = RecordEvent<'a>>,
        company_zone: &str,
        mode: &'a str,
    ) -> Self {
        let company_zone = TimeZone::get(company_zone).unwrap_or(TimeZone::UTC);
        let entries = events
            .into_iter()
            .map(
                |RecordEvent {
                     event,
                     title,
                     changes,
                     collapsed,
                 }| Entry {
                    company: Moment::new(event.when, company_zone.clone()),
                    utc: Moment::new(event.when, TimeZone::UTC),
                    event,
                    title,
                    record_changes: changes,
                    collapsed,
                },
            )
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

    /// A secondary timeline. Mark creation with `Circle::Created` so the
    /// count covers moves only. Keep creation in the unfolded chronology.
    pub fn expandable_card(&self, id: &str, change: &str) -> askama::Result<crate::Html> {
        let count = self
            .entries
            .iter()
            .filter(|row| !matches!(row.event.circle, Circle::Created))
            .count();
        if count == 0 {
            return Ok(crate::Html::EMPTY);
        }
        let suffix = if count == 1 { "" } else { "s" };
        crate::Html::render(&crate::ExpandableCard {
            id,
            title: self.label,
            summary: &format!("{count} {change}{suffix}"),
            body: crate::Html::render(self)?,
            ..Default::default()
        })
    }

    fn starts_day(&self, &index: &usize) -> bool {
        index == 0
            || self.entries[index - 1].moment(self.mode).date
                != self.entries[index].moment(self.mode).date
    }
}
