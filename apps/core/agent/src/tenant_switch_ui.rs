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
        "AI apps connected by people in this tenant can read and save according to their permissions. Turning this off stops all AI requests, cancels pending reviews and 2FA confirmations, and holds or cancels non-running AI-started jobs (including retries and later slices) without revoking connections."
    } else {
        "AI Connect is off in this tenant. Every AI request here is refused, and non-running AI-started jobs (including retries and later slices) are held or cancelled. Connections keep their switches and permissions and resume when you turn this back on; held jobs stay waiting until their starter resumes or cancels them."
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
