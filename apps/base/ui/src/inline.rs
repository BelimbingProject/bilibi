//! Read-first facts and per-fact commit outcomes. Owners authorize, validate and
//! persist each intent; these adapters never treat a browser draft as stored.
//! See `docs/inline-editing.md` and the `u5-inline` running-app specimen.
use crate::Html;
use askama::Template;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    future::Future,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CommitStatus {
    #[default]
    None,
    /// What an owner reports for a successful write. It draws nothing beside the fact:
    /// `CommitStates::put` turns it into `Committed`, which the browser answers with the
    /// shared success flash.
    Saved,
    /// A `Saved` recorded by `CommitStates::put`; the number identifies that save so the
    /// browser flashes it once, however often the page is patched or redrawn.
    Committed(u64),
    Error(String),
    Conflict {
        label: String,
        value: Html,
    },
}
impl CommitStatus {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Saved | Self::Committed(_) => "saved",
            Self::Error(_) => "error",
            Self::Conflict { .. } => "conflict",
        }
    }
    pub fn message(&self) -> &str {
        match self {
            Self::Error(message) => message,
            _ => "",
        }
    }
    pub fn conflict(&self) -> Option<(&str, &Html)> {
        match self {
            Self::Conflict { label, value } => Some((label, value)),
            _ => None,
        }
    }
    pub fn stale(message: impl Into<String>) -> Self {
        if InlineRead::mark_stale() {
            Self::Error("The record changed again. Edit this field to try again.".into())
        } else {
            Self::Error(message.into())
        }
    }
    pub fn present(&self) -> bool {
        *self != Self::None
    }
    /// The save this confirmation belongs to; see [`CommitStatus::Committed`].
    pub fn sequence(&self) -> Option<u64> {
        match self {
            Self::Committed(sequence) => Some(*sequence),
            _ => None,
        }
    }
    /// A refusal, failure or conflict: it stays beside its fact until the fact is committed
    /// again, and describes the trigger and editor. A save has no text beside the fact.
    pub fn lasting(&self) -> bool {
        matches!(self, Self::Error(_) | Self::Conflict { .. })
    }
    /// A write refused for a reason the owner has no noun for. Keep fatal live errors for a lost
    /// session or parent; a failed write reports on its fact and keeps the page.
    pub fn failure() -> Self {
        Self::Error(
            "The change was not saved. Try again, and tell your administrator if it keeps failing."
                .into(),
        )
    }
    /// Names a bounded portion of the rejected input so the reason stays visible; a cleared
    /// value names the field instead. A reason that starts in lower case continues the field
    /// ("should be at most 3 character(s)"); one that starts in upper case is its own
    /// sentence. Do not pass secrets; their owners supply a refusal without the value.
    pub fn refusal(label: &str, submitted: &str, reasons: &[&str]) -> Self {
        let value = submitted.trim();
        let label = label.trim();
        let field = capitalised(label);
        let subject = if value.is_empty() {
            field.clone()
        } else {
            let mut excerpt: String = value.chars().take(60).collect();
            if value.chars().count() > 60 {
                excerpt.push('…');
            }
            format!("\"{excerpt}\"")
        };
        let reasons: Vec<&str> = reasons
            .iter()
            .map(|reason| reason.trim().trim_end_matches('.').trim_end())
            .filter(|reason| !reason.is_empty())
            .collect();
        if reasons.is_empty() {
            return Self::Error(format!("{subject} was not saved."));
        }
        let (sentences, predicates): (Vec<&str>, Vec<&str>) = reasons
            .into_iter()
            .partition(|reason| reason.starts_with(char::is_uppercase));
        let mut parts = Vec::with_capacity(sentences.len() + 1);
        if !predicates.is_empty() {
            let owner = if value.is_empty() { "It" } else { &field };
            parts.push(format!("{owner} {}", predicates.join(", ")));
        }
        parts.extend(sentences.into_iter().map(str::to_owned));
        let body = parts.join(". ");
        let end = if body.ends_with(['?', '!']) { "" } else { "." };
        Self::Error(format!("{subject} was not saved: {body}{end}"))
    }
}

/// Raises the first letter: callers name some fields in lower case ("name") to run them
/// into a reason, and a refusal that opens with the field must start a sentence.
fn capitalised(label: &str) -> String {
    let mut chars = label.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// Only the most recent commit carries a save. Refusals stay on their own fact
/// until that fact is committed again; a success elsewhere does not clear them.
#[derive(Clone, Debug, Default)]
pub struct CommitStates(BTreeMap<String, CommitStatus>);
impl CommitStates {
    pub fn get(&self, field: &str) -> CommitStatus {
        self.0.get(field).cloned().unwrap_or_default()
    }
    pub fn put(&mut self, field: impl Into<String>, status: CommitStatus) {
        self.clear_saved();
        let status = if status == CommitStatus::Saved {
            CommitStatus::Committed(next_sequence())
        } else {
            status
        };
        self.0.insert(field.into(), status);
    }
    /// A write forbidden by a freshly checked capability is the whole outcome:
    /// call this, then reply with the page
    /// re-rendered readonly and its own wording as the `LiveBody` notice.
    /// `Error::Forbidden` would clear the whole live page instead.
    pub fn clear_saved(&mut self) {
        self.0.retain(|_, status| status.kind() != "saved");
    }
    /// Drops every recorded outcome (for example after a lifecycle change makes
    /// the record read-only or switches the panel's company).
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// Unique across pages, sessions and restarts (a browser tab outlives a server), so the
/// browser can tell a new save from one it has already flashed.
fn next_sequence() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64);
    let update = LAST.try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
        Some(now.max(last + 1))
    });
    update.map_or(now, |last| now.max(last + 1))
}

#[derive(Template, Clone, Debug)]
#[template(
    source = r#"{% import "inline.html" as inline %}{% call inline::commit_status(id=id, status=status) %}{% endcall %}"#,
    ext = "html"
)]
pub struct CommitOutcome {
    pub id: String,
    pub status: CommitStatus,
}
impl CommitOutcome {
    /// Beside a control that draws its own refusal (a picker's errors): the save alone,
    /// so it raises the shared success flash without repeating the refusal.
    pub fn saved(id: impl Into<String>, status: CommitStatus) -> Self {
        Self {
            id: id.into(),
            status: if status.lasting() {
                CommitStatus::None
            } else {
                status
            },
        }
    }
}

tokio::task_local! {
    static INLINE_READ: RefCell<InlineRead>;
}

#[derive(Clone, Default)]
pub struct InlineRead {
    pub fact: String,
    pub id: String,
    pub field: String,
    pub event: String,
    pub original: String,
    pub version: Option<String>,
    pub conflict: bool,
    pub stale: bool,
    pub writing: bool,
}

impl InlineRead {
    pub fn mark_stale() -> bool {
        INLINE_READ
            .try_with(|read| {
                let mut read = read.borrow_mut();
                read.stale = read.writing;
                read.stale
            })
            .unwrap_or(false)
    }

    /// Runs `render` with this read in scope, returning what it recorded.
    /// `render` is boxed before the scope is built: an `async` wrapper that
    /// owns a future keeps it twice (the capture and the awaited value), and
    /// on the live path those copies overflowed an unoptimised build's
    /// worker stack (#965).
    pub fn during<F: Future>(self, render: F) -> impl Future<Output = (F::Output, Self)> {
        let render = Box::pin(render);
        INLINE_READ.scope(RefCell::new(self), async {
            let output = render.await;
            let read = INLINE_READ.with(RefCell::take);
            (output, read)
        })
    }
}

#[derive(Clone, Debug)]
pub struct InlineField {
    pub id: String,
    pub id_value: String,
    pub name: String,
    pub label: String,
    pub value: String,
    pub comparison_value: Option<String>,
    /// Optional read text when the editor value has a native input format.
    pub display_value: Option<String>,
    pub display_html: Option<Html>,
    pub timezone: String,
    /// Native input type, defaulting to text for facts.
    pub input_type: &'static str,
    pub version: String,
    pub save_event: String,
    pub allow_empty: bool,
    pub editable: bool,
    pub editing: bool,
    pub autofocus: bool,
    pub placeholder: String,
    /// One short plain sentence under the fact, like a field's hint.
    pub hint: String,
    pub status: CommitStatus,
    pub class: String,
    pub input_class: String,
    /// The trigger's name is the label, then the text it shows, read from the
    /// page as it is now (`aria-labelledby`), not the label alone.
    pub name_with_text: bool,
}
impl InlineField {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        label: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        let id = id.into();
        Self {
            id_value: id.clone(),
            id,
            name: name.into(),
            label: label.into(),
            value: value.into(),
            comparison_value: None,
            display_value: None,
            display_html: None,
            timezone: String::new(),
            input_type: "text",
            version: String::new(),
            save_event: "save_field".into(),
            allow_empty: false,
            editable: true,
            editing: false,
            autofocus: true,
            placeholder: String::new(),
            hint: String::new(),
            status: CommitStatus::None,
            class: String::new(),
            input_class: String::new(),
            name_with_text: false,
        }
    }
    pub fn version(mut self, version: impl ToString) -> Self {
        self.version = version.to_string();
        self
    }
    pub fn display_value(mut self, value: impl Into<String>) -> Self {
        self.display_value = Some(value.into());
        self
    }
    pub fn input_type(mut self, input_type: &'static str) -> Self {
        self.input_type = input_type;
        self
    }
    pub fn status(mut self, status: CommitStatus) -> Self {
        self.status = status;
        self
    }
    pub fn allow_empty(mut self) -> Self {
        self.allow_empty = true;
        self
    }
    pub fn readonly(mut self) -> Self {
        self.editable = false;
        self
    }
    /// What the trigger says while the value is empty, in place of the em dash;
    /// for a fact that adds rather than edits.
    pub fn placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.placeholder = placeholder.into();
        self
    }
    /// Name the trigger "label: shown text", so a row of like editors in a
    /// list each say which item they edit and hold their visible text (WCAG
    /// 2.5.3 Label in Name), and the name follows the text after a save.
    pub fn name_with_text(mut self) -> Self {
        self.name_with_text = true;
        self
    }
    /// Whether the trigger takes its name from the label and its shown text.
    pub fn named_with_text(&self) -> bool {
        self.name_with_text && self.display_html.is_none()
    }
    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = hint.into();
        self
    }
    pub fn rendered_status(&self) -> CommitStatus {
        self.status_with_display(self.display_html.as_ref())
    }

    pub fn rendered_choice_status(&self, display: &Html) -> CommitStatus {
        self.status_with_display(Some(display))
    }

    fn status_with_display(&self, display: Option<&Html>) -> CommitStatus {
        INLINE_READ
            .try_with(|read| {
                let mut read = read.borrow_mut();
                if read.writing
                    || self.id != read.fact
                    || self.id_value != read.id
                    || self.name != read.field
                    || self.save_event != read.event
                {
                    return self.status.clone();
                }
                read.version = Some(self.version.clone());
                let current = self.comparison_value.as_deref().unwrap_or(&self.value);
                if current == read.original {
                    return self.status.clone();
                }
                read.conflict = true;
                let label = self.label.strip_prefix("Edit ").unwrap_or(&self.label);
                if !self.editable {
                    return CommitStatus::Error(format!(
                        "Someone else just changed {label} while you were editing, so your change was not saved."
                    ));
                }
                CommitStatus::Conflict {
                    label: label.into(),
                    value: display
                        .cloned()
                        .unwrap_or_else(|| Html::text(self.display())),
                }
            })
            .unwrap_or_else(|_| self.status.clone())
    }

    /// The trigger's `aria-describedby`: the hint, then the outcome.
    pub fn described_by(&self, status: &CommitStatus) -> String {
        let mut ids = Vec::new();
        if !self.hint.is_empty() {
            ids.push(format!("{}-hint", self.id));
        }
        if status.lasting() {
            ids.push(format!("{}-status", self.id));
        }
        ids.join(" ")
    }
    /// The date editor's box text for a `date` field: see
    /// [`crate::forms::Field::date_text`].
    pub fn date_text(&self) -> String {
        crate::forms::date_text(self.input_type, &self.value)
    }

    /// Whether the editor is the shared typed date or time box.
    pub fn is_date(&self) -> bool {
        matches!(self.input_type, "date" | "datetime-local" | "time")
    }

    pub fn date_placeholder(&self) -> &'static str {
        if self.placeholder.is_empty() {
            crate::forms::date_placeholder(self.input_type)
        } else {
            ""
        }
    }

    pub fn display(&self) -> &str {
        if let Some(value) = self.display_value.as_deref() {
            return value;
        }
        match (self.value.is_empty(), self.placeholder.is_empty()) {
            (false, _) => &self.value,
            (true, false) => &self.placeholder,
            (true, true) => "—",
        }
    }
}

#[derive(Template, Clone, Debug)]
#[template(
    source = r#"{% import "inline.html" as inline %}{% call inline::inline_edit(field=field) %}{% endcall %}"#,
    ext = "html"
)]
pub struct InlineEdit {
    pub field: InlineField,
}

#[derive(Template, Clone, Debug)]
#[template(
    source = r#"{% import "inline.html" as inline %}{% call inline::inline_long_text(field=field, rows=rows) %}{% endcall %}"#,
    ext = "html"
)]
pub struct InlineLongText {
    pub field: InlineField,
    pub rows: u16,
}

/// Choice vocabulary and editor remain the owner's: render a shared `Field`
/// select or `Combobox` as `editor` (without its own server event). The shell
/// commits change/Enter and cancels Escape or focus leaving the editor.
#[derive(Template, Clone, Debug)]
#[template(
    source = r#"{% import "inline.html" as inline %}{% call inline::inline_choice(field=field, display=display, editor=editor) %}{% endcall %}"#,
    ext = "html"
)]
pub struct InlineChoice {
    pub field: InlineField,
    pub display: Html,
    pub editor: Html,
}

/// Read-first cell with an owner-rendered form (including secrets and 2FA).
/// Unlike text facts, Save is explicit. The owner holds editing state, validates
/// each submission and closes only on success.
#[derive(Template, Debug)]
#[template(
    source = r#"{% import "inline.html" as inline %}{% call inline::inline_form(cell=self) %}{% endcall %}"#,
    ext = "html"
)]
pub struct InlineForm {
    pub compact: bool,
    pub id: String,
    pub key: String,
    pub label: String,
    pub value: String,
    pub hint: String,
    pub editing: bool,
    pub open_event: String,
    pub cancel_event: String,
    pub form: Html,
    pub status: CommitStatus,
}

/// A section whose pencil sits in its heading and whose editor replaces the
/// facts below it. It gives that editor the `InlineForm` keyboard contract:
/// Escape raises `cancel_event`, Enter in a field submits, the first field
/// takes focus on opening, and the first button of the section (the pencil)
/// takes it back on closing. A key a field already used (an open list closed by
/// Escape) does not count. The owner holds `editing` and renders the heading's
/// pencil first.
#[derive(Template, Debug)]
#[template(
    source = r#"{% import "inline.html" as inline %}{% call inline::inline_section(section=self) %}{% endcall %}"#,
    ext = "html"
)]
pub struct InlineSection {
    pub id: String,
    pub editing: bool,
    pub cancel_event: String,
    pub body: Html,
}

/// Read-first fact backed by a server-searched combobox: clicking the fact
/// opens the combobox in the fact's place with no second label and no Change
/// button. Choosing an option raises `pick_event`, clearing raises
/// `clear_event`, and Escape or focus leaving raises `cancel_event`.
#[derive(Template, Clone, Debug)]
#[template(
    source = r#"{% import "inline.html" as inline %}{% call inline::inline_picker(picker=self) %}{% endcall %}"#,
    ext = "html"
)]
pub struct InlinePicker {
    pub id: String,
    pub label: String,
    pub form_id: String,
    pub search_name: String,
    pub display: Html,
    pub editable: bool,
    pub editing: bool,
    pub query: String,
    pub placeholder: String,
    pub selected: String,
    pub hits: Vec<crate::PickerHit>,
    pub open_event: String,
    pub search_event: String,
    pub pick_event: String,
    pub clear_event: String,
    pub clear_label: String,
    pub cancel_event: String,
    pub key: String,
    pub status: CommitStatus,
}

impl InlinePicker {
    /// Empty assignments use the same trigger and keyboard behaviour as
    /// named assignments. Never offer to clear an already empty value.
    pub fn unassigned(mut self) -> Self {
        if self.selected.is_empty() {
            self.display = Html::text("Unassigned");
            self.clear_event.clear();
        }
        self
    }

    pub fn combobox(&self) -> crate::Combobox {
        crate::Combobox::new(format!("{}-input", self.id), &self.search_name)
            .value(&self.selected)
            .placeholder(&self.placeholder)
            .aria_label(&self.label)
            .wrapper_class("mb-0")
            .options(
                self.hits
                    .iter()
                    .map(|hit| {
                        crate::Choice::new(&hit.label, &hit.value)
                            .detail(&hit.kind_label)
                            .with_instant(hit.instant.clone())
                    })
                    .collect(),
            )
    }

    pub fn described_by(&self) -> String {
        if self.status.lasting() {
            format!("{}-status", self.id)
        } else {
            String::new()
        }
    }
}
