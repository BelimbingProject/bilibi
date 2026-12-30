//! The wordmark (`DESIGN.md`, Character): the installation's own logo and
//! name when its `Brand` has them, otherwise the Bilibi mark, then "bilibi" in
//! lowercase in its own face, on one line. The `wordmark` macro in
//! `templates/components.html` owns the DOM and `.ui-wordmark` in
//! `assets/css/theme.css` the look.

/// Where the wordmark is drawn: at the top of the workspace sidebar, or as the
/// brand line of a credential page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WordmarkSize {
    #[default]
    Sidebar,
    Credential,
}

impl WordmarkSize {
    pub fn class(&self) -> &'static str {
        match self {
            Self::Sidebar => "ui-wordmark-sidebar",
            Self::Credential => "ui-wordmark-credential",
        }
    }

    /// The mark's box in CSS pixels, reserved before the stylesheet loads.
    pub fn mark_pixels(&self) -> u8 {
        match self {
            Self::Sidebar => 16,
            Self::Credential => 35,
        }
    }
}
