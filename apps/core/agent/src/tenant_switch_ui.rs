//! Tenant-admin UI for the per-tenant AI Connect switch on `/settings/ai-connections`.
use bilibi_database::{Error, Result};
use bilibi_ui::{Html, SectionHeading, Toggle};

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
        "AI apps can read and save according to their permissions. Turning this off stops requests, cancels reviews and holds or cancels queued AI jobs."
    } else {
        "AI Connect is off here. Queued AI jobs are held or cancelled, and turning this back on does not resume held jobs."
    };
    Html::render(&SectionHeading {
        id: "tenant-ai-switch-heading",
        title: "AI Connect in this tenant",
        description,
        actions: toggle,
        ..SectionHeading::default()
    })
    .map_err(|_| Error::Internal)
}
