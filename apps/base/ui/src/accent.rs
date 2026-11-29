//! Choosing an installation's accent (`DESIGN.md`, Character, Adopter
//! brand). `AccentPicker` offers every palette of [`Accent`] as a named
//! swatch. The macro in `templates/components.html` owns the DOM and
//! `.ui-accent-*` in `assets/css/app.css` the look: the palettes are the ones
//! the page itself takes from `data-accent`, so a swatch cannot drift from
//! what choosing it draws.
use crate::Accent;
use askama::Template;

/// One button per accent, the one in effect pressed and ticked. A click raises
/// `event` with the accent's stored value as `key`; the owner saves it and
/// answers. `disabled` shows the choice to a reader who may not change it.
#[derive(Template, Clone, Copy, Debug)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::accent_picker(control=self) %}{% endcall %}"#,
    ext = "html"
)]
pub struct AccentPicker<'a> {
    pub id: &'a str,
    /// The group's accessible name ("Accent colour").
    pub label: &'a str,
    pub event: &'a str,
    pub value: Accent,
    pub disabled: bool,
}

impl AccentPicker<'static> {
    /// The specimen's picker: a choice, or one shown to a reader who may not
    /// change it.
    pub(crate) fn specimen(disabled: bool) -> Self {
        Self {
            id: if disabled {
                "specimen-accent-picker-disabled"
            } else {
                "specimen-accent-picker"
            },
            label: if disabled {
                "Accent colour, read only"
            } else {
                "Accent colour"
            },
            event: "specimen_accent",
            value: if disabled {
                Accent::Violet
            } else {
                Accent::Teal
            },
            disabled,
        }
    }
}
