//! The `FileInput` template model built by [`super::Uploads::input`].
use super::{UploadEntry, UploadError, UploadSpec};
use askama::Template;

/// A file input with its entry list. Built by [`super::Uploads::input`]; the
/// `forms::file_input` macro renders it, as does `Html::render(&input)`.
#[derive(Template, Debug)]
#[template(
    source = r#"{% import "forms.html" as forms %}{% call forms::file_input(input=self) %}{% endcall %}"#,
    ext = "html"
)]
pub struct FileInput<'a> {
    pub id: String,
    pub label: String,
    pub hint: String,
    /// Replaces the control class entirely.
    pub class: String,
    pub wrapper_class: String,
    pub disabled: bool,
    /// The file is mandatory. The label shows the star and the input is `required`.
    pub required: bool,
    /// Choose one file with a button and submit its enclosing form on arrival.
    pub immediate: bool,
    pub change_event: String,
    pub spec: &'a UploadSpec,
    pub entries: Vec<&'a UploadEntry>,
    pub errors: Vec<UploadError>,
}

impl FileInput<'_> {
    /// For a single-file form whose choice is the action itself.
    pub fn immediate(mut self) -> Self {
        assert_eq!(self.spec.max_entries, 1, "immediate upload needs one file");
        self.immediate = true;
        self
    }

    pub fn change_event(mut self, event: impl Into<String>) -> Self {
        assert_eq!(self.spec.max_entries, 1, "changing a file needs one entry");
        self.change_event = event.into();
        self
    }

    pub fn can_choose(&self) -> bool {
        self.change_event.is_empty() || !self.entries.iter().any(|entry| entry.valid())
    }

    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = hint.into();
        self
    }

    pub fn class(mut self, class: impl Into<String>) -> Self {
        self.class = class.into();
        self
    }

    pub fn wrapper_class(mut self, class: impl Into<String>) -> Self {
        self.wrapper_class = class.into();
        self
    }

    /// A final record accepts no more files; the control and every Remove
    /// are disabled.
    pub fn disabled(mut self) -> Self {
        self.disabled = true;
        self
    }

    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    pub fn name(&self) -> &str {
        &self.spec.name
    }

    pub fn multiple(&self) -> bool {
        self.spec.max_entries > 1
    }

    pub fn choose_label(&self) -> &str {
        if self.immediate {
            &self.label
        } else if self.multiple() {
            "Choose files"
        } else if self.entries.is_empty() {
            "Choose file"
        } else {
            "Change file"
        }
    }

    pub fn wrapper(&self) -> &str {
        if self.wrapper_class.is_empty() {
            "mb-4"
        } else {
            &self.wrapper_class
        }
    }

    /// The browser draws the control itself.
    pub fn control_class(&self) -> &str {
        if self.class.is_empty() {
            "block w-full text-sm text-ink file:mr-3 file:rounded-md file:border file:border-line file:bg-surface file:px-3 file:py-1.5 file:text-sm file:font-medium file:text-ink disabled:cursor-not-allowed disabled:text-ink-subtle"
        } else {
            &self.class
        }
    }

    pub fn invalid(&self) -> bool {
        !self.errors.is_empty() || self.entries.iter().any(|entry| !entry.valid())
    }

    pub fn described_by(&self) -> String {
        crate::forms::described_by(&self.id, !self.hint.is_empty(), self.errors.len())
    }

    /// The input's own refusals as sentences.
    pub fn error_messages(&self) -> Vec<String> {
        self.errors
            .iter()
            .map(|error| error.message(self.spec))
            .collect()
    }

    /// An entry's refusal as a sentence, when it has one.
    pub fn entry_message(&self, entry: &UploadEntry) -> Option<String> {
        entry.error.map(|error| error.message(self.spec))
    }
}
