//! A catalogue supplies the same searchable names for a form and a record fact.
//! The owner still validates the posted code on save.
use crate::{Choice, Combobox, Html, InlineChoice, InlineField, OptionList};

#[derive(Clone, Debug)]
pub struct CodedField {
    options: Vec<Choice>,
    options_from: String,
}

impl CodedField {
    pub fn new(options: Vec<Choice>) -> Self {
        Self {
            options,
            options_from: String::new(),
        }
    }

    /// Take the option rows from the shared [`OptionList`] with this id
    /// instead of repeating them in every control the field builds.
    pub fn options_from(mut self, id: impl Into<String>) -> Self {
        self.options_from = id.into();
        self
    }

    /// The one [`OptionList`] this field's controls share, when rendered once
    /// on the page.
    pub fn option_list(&self, id: &str) -> OptionList {
        OptionList::new(id, self.options.clone()).detail_below()
    }

    pub fn in_form(self, id: &str, name: &str, label: &str) -> Combobox {
        let combo = Combobox::new(id, name)
            .label(label)
            .options(self.options)
            .detail_below();
        if self.options_from.is_empty() {
            combo
        } else {
            combo.options_from(self.options_from)
        }
    }

    pub fn inline(self, field: InlineField) -> askama::Result<InlineChoice> {
        let mut editor = self
            .in_form(&format!("{}-input", field.id), &field.name, "")
            .aria_label(&field.label)
            .value(&field.value)
            .wrapper_class("mb-0");
        editor.attrs.required = !field.allow_empty;
        // Keep a historic code readable without offering it for new records.
        let text = editor
            .selected()
            .map_or(field.display(), |choice| &choice.label);
        Ok(InlineChoice {
            display: Html::text(text),
            editor: Html::render(&editor)?,
            field,
        })
    }
}
