//! Single-slot flash message for Company pages.
use bilibi_ui::{FlashMap, StatusKind, NO_FLASH};

pub(crate) fn admin_denied() -> String {
    bilibi_ui::forbidden("change company administration data")
}

/// The page's one flash message, by kind,
/// rendered by the page's own `flash_group`.
#[derive(Default)]
pub(crate) struct Flash(Option<(StatusKind, String)>);
impl Flash {
    pub fn put(&mut self, kind: StatusKind, message: impl Into<String>) {
        self.0 = Some((kind, message.into()));
    }
    pub fn clear(&mut self) {
        self.0 = None;
    }
    /// The message for the page a redirect lands on (`LiveBody.flash`).
    pub fn take(&mut self) -> Option<(StatusKind, String)> {
        self.0.take()
    }
    /// The browser dismissed the message of this kind.
    pub fn dismiss(&mut self, key: Option<&str>) {
        if self
            .0
            .as_ref()
            .is_some_and(|(kind, _)| Some(kind.name()) == key)
        {
            self.0 = None;
        }
    }
    pub fn map(&self) -> FlashMap<'_> {
        let mut flash = NO_FLASH;
        if let Some((kind, message)) = &self.0 {
            match kind {
                StatusKind::Success => flash.success = message,
                StatusKind::Error => flash.error = message,
                StatusKind::Warning => flash.warning = message,
                StatusKind::Info => flash.info = message,
            }
        }
        flash
    }
}
