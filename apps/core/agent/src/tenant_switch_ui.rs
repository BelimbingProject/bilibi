//! Tenant-admin UI for the per-tenant AI Connect switch on `/settings/ai-connections`.
use bilibi_database::{Error, Result};
use bilibi_ui::{FlashMap, Html, SectionHeading, StatusKind, Toggle, NO_FLASH};

/// The page's one flash, shown until dismissed or the page is left.
#[derive(Clone)]
pub(crate) struct Flash {
    pub(crate) kind: StatusKind,
    pub(crate) message: std::borrow::Cow<'static, str>,
}

impl Flash {
    pub(crate) fn new(
        kind: StatusKind,
        message: impl Into<std::borrow::Cow<'static, str>>,
    ) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

pub(crate) fn flash_map(flash: Option<&Flash>) -> FlashMap<'_> {
    let mut messages = NO_FLASH;
    if let Some(flash) = flash {
        match flash.kind {
            StatusKind::Success => messages.success = &flash.message,
            StatusKind::Error => messages.error = &flash.message,
            StatusKind::Warning => messages.warning = &flash.message,
            StatusKind::Info => messages.info = &flash.message,
        }
    }
    messages
}

pub(crate) fn clear_flash(flash: &mut Option<Flash>, key: &str) {
    if flash.as_ref().is_some_and(|f| f.kind.name() == key) {
        *flash = None;
    }
}

pub(crate) fn render_heading(tenant: &str) -> Result<Html> {
    let administration = format!("Tenant administration · {tenant}");
    Html::render(&SectionHeading {
        id: "ai-tenant-administration-heading",
        title: &administration,
        class: "ui-before",
        ..SectionHeading::default()
    })
    .map_err(|_| Error::Internal)
}

pub(crate) fn render_control(enabled: bool) -> Result<Html> {
    let toggle = Html::render(&Toggle {
        on: enabled,
        label: "AI Connect in this tenant",
        id: "tenant-ai-switch-toggle",
        event: if enabled {
            "tenant_ai_off"
        } else {
            "tenant_ai_on"
        },
        ..Toggle::default()
    })
    .map_err(|_| Error::Internal)?;
    let description = if enabled {
        ""
    } else {
        "AI Connect is off here. Queued AI jobs are held or cancelled, and turning this back on does not resume held jobs."
    };
    Html::render(&SectionHeading {
        id: "tenant-ai-switch-heading",
        title: "Access in this tenant",
        description,
        actions: toggle,
        ..SectionHeading::default()
    })
    .map_err(|_| Error::Internal)
}
