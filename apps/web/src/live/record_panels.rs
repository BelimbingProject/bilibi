//! Complete a staff Domain record's own panel selection. Exact-kind embeds
//! use module-specific names, but these shared slots need the registered
//! record key and canonical ID, just like Recently opened.
use crate::App;
use bilibi_base::records::{Records, SERVICE};
use bilibi_database::{Error, Result};
use bilibi_module_registry::contributions::{Embed, EmbedContext, EMBEDS};
use bilibi_ui::page::{LiveBody, PanelSpec};

pub(super) fn complete(
    app: &App,
    path: &str,
    body: &mut LiveBody,
    specs: &mut Vec<PanelSpec>,
) -> Result<()> {
    let records = app.services.get::<Records>(SERVICE)?;
    let Some((kind, id)) = records.record_on_path(path) else {
        return Ok(());
    };
    let owner = records.module(kind);
    if !bilibi_domains::MODULES
        .iter()
        .any(|&(module, _)| Some(module) == owner)
    {
        return Ok(());
    }

    let start = specs.len();
    for entry in app.services.catalog()?.entries::<Embed>(EMBEDS)? {
        if specs.len() >= PanelSpec::MAX_PER_PAGE {
            break;
        }
        let embed = entry.get::<Embed>()?;
        if !matches!(embed.context, EmbedContext::Record { kind: "*" })
            || !matches!(embed.slot, "record.documents" | "record.activities")
            || specs.iter().any(|spec| spec.embed == entry.id)
        {
            continue;
        }
        // A panel slot preserves its contents across patches. A different
        // record must never inherit the previous record's form or uploads.
        let anchor = format!("record-panel-{:x}", super::digest(&[entry.id, kind, &id]));
        specs.push(PanelSpec {
            path: [
                ("panel".into(), anchor.clone()),
                ("kind".into(), kind.into()),
                ("id".into(), id.clone()),
            ]
            .into(),
            id: anchor,
            embed: entry.id.into(),
            query: Default::default(),
        });
    }
    body.append_panels(&specs[start..])
        .map_err(|_| Error::Internal)
}
