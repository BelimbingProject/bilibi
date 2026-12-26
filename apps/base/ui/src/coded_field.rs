//! A catalogue supplies the same searchable names for a form and a record fact.
//! The owner still validates the posted code on save.
use crate::{Choice, Combobox, Html, InlineChoice, InlineField};

#[derive(Clone, Debug)]
pub struct CodedField {
    options: Vec<Choice>,
}

impl CodedField {
    pub fn new(options: Vec<Choice>) -> Self {
        Self { options }
    }

    pub fn in_form(self, id: &str, name: &str, label: &str) -> Combobox {
        Combobox::new(id, name)
            .label(label)
            .options(self.options)
            .detail_below()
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
