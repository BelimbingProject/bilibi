//! Choosing and previewing an installation's accent (`DESIGN.md`, Character,
//! Adopter brand). `AccentPicker` offers every palette of [`Accent`] as a
//! named swatch; `BrandPreview` draws a brand as the light and the dark theme
//! show it, whatever theme the reader is in. The macros in
//! `templates/components.html` own the DOM and `.ui-accent-*` and
//! `.ui-brand-*` in `assets/css/app.css` the look: the palettes are the ones
//! the page itself takes from `data-accent`, so a swatch cannot drift from
//! what choosing it draws.
use crate::{Accent, Brand};
use askama::Template;
use std::sync::LazyLock;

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

/// `brand` in a light and a dark sample side by side: its wordmark in a top
/// bar, the current menu item and a primary button. For looking only.
#[derive(Template, Clone, Copy, Debug)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::brand_preview(preview=self) %}{% endcall %}"#,
    ext = "html"
)]
pub struct BrandPreview<'a> {
    pub id: &'a str,
    pub brand: &'a Brand,
}

impl BrandPreview<'_> {
    /// The `data-scheme` value of each sample and its caption.
    pub const SCHEMES: [(&'static str, &'static str); 2] = [("light", "Light"), ("dark", "Dark")];
}

/// The brand the component specimen draws: an installation's own name in teal.
static SPECIMEN_BRAND: LazyLock<Brand> = LazyLock::new(|| Brand {
    name: "Acme Trading".into(),
    accent: Accent::Teal,
    ..Brand::default()
});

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

impl<'a> BrandPreview<'a> {
    pub fn new(id: &'a str, brand: &'a Brand) -> Self {
        Self { id, brand }
    }
}

impl BrandPreview<'static> {
    pub(crate) fn specimen() -> Self {
        Self::new("specimen-brand-preview", &SPECIMEN_BRAND)
    }
}
