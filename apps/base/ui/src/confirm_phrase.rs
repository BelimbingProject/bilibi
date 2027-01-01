//! The box a person types into before a deletion nothing can undo.
use crate::{ConfirmDialog, Field, Form, Html, InputKind, Modal, ModalWidth};
use askama::Template;
use serde_json::Value;

/// The posted field name, the same on every form.
pub const DELETION_PHRASE_FIELD: &str = "deletion_phrase";

/// "Type **permanently delete Jane Tan** to confirm", and the box for it. The
/// form's submit button waits until the text matches; that is only a help, and
/// the owner checks the phrase again where it deletes
/// (`bilibi_tenancy::Scope::confirm_deletion`). Never fill the box from the
/// server: the person types it.
#[derive(Template, Clone, Debug)]
#[template(
    source = r#"{% import "forms.html" as forms %}{% call forms::confirm_phrase(phrase=self) %}{% endcall %}"#,
    ext = "html"
)]
pub struct ConfirmPhrase {
    pub id: String,
    pub phrase: String,
    pub error: String,
}

impl ConfirmPhrase {
    /// `phrase` is `bilibi_tenancy::deletion_phrase(name)`.
    pub fn new(id: impl Into<String>, phrase: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            phrase: phrase.into(),
            error: String::new(),
        }
    }

    pub fn error(mut self, error: impl Into<String>) -> Self {
        self.error = error.into();
        self
    }

    /// What the live event carried, for `Scope::presenting_deletion_phrase`.
    pub fn posted(event: &Value) -> &str {
        event
            .get(DELETION_PHRASE_FIELD)
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    /// The input alone; the macro draws the label, which emphasises the phrase.
    pub fn field(&self) -> Field {
        let field = Field::named(DELETION_PHRASE_FIELD)
            .id(format!("{}-value", self.id))
            .wrapper_class("mb-0")
            .autocomplete("off")
            .attr("autocapitalize", "off")
            .attr("autocorrect", "off")
            .attr("spellcheck", "false");
        if self.error.is_empty() {
            field
        } else {
            field.error(&self.error)
        }
    }
}

impl ConfirmDialog<'_> {
    /// The destructive confirmation of a deletion nothing can undo: the person
    /// types the phrase first. `confirm_event` is then a form's submit, and it
    /// carries the text. Anything that can be restored keeps
    /// [`destructive`](Self::destructive).
    pub fn typed(self, phrase: &ConfirmPhrase) -> askama::Result<Html> {
        self.render_typed(phrase, None)
    }

    /// Like [`typed`](Self::typed), and carries `key` in a hidden field so a
    /// list or shared action page verifies it acts on the opened record revision.
    pub fn typed_with_key(self, phrase: &ConfirmPhrase, key: &str) -> askama::Result<Html> {
        self.render_typed(phrase, Some(key))
    }

    fn render_typed(self, phrase: &ConfirmPhrase, key: Option<&str>) -> askama::Result<Html> {
        let mut actions = Html::render(&crate::Button {
            id: &format!("{}-cancel", self.id),
            button_type: "button",
            event: self.cancel_event,
            body: Html::text("Cancel"),
            ..crate::Button::default()
        })?;
        actions.push(&Html::render(&crate::Button {
            id: &format!("{}-confirm", self.id),
            button_type: "submit",
            variant: crate::ButtonVariant::Danger,
            working: self.working,
            body: Html::text(self.confirm),
            ..crate::Button::default()
        })?);
        let mut body = match key {
            Some(key) => Html::render(
                &Field::named("key")
                    .id(format!("{}-key", self.id))
                    .kind(InputKind::Hidden)
                    .value(key),
            )?,
            None => Html::EMPTY,
        };
        body.push(&Html::render(phrase)?);
        let form = Html::render(&Form {
            id: &format!("{}-form", self.id),
            event: self.confirm_event,
            body,
            actions,
            ..Form::default()
        })?;
        Html::render(&Modal {
            id: self.id,
            title: self.consequence,
            cancel_event: self.cancel_event,
            width: ModalWidth::Compact,
            description: self.detail,
            role: "alertdialog",
            body: form,
            ..Modal::default()
        })
    }
}
