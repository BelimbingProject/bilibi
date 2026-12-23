//! Record panels contributed for a product detail page.
use bilibi_module_registry::{
    contributions::{Access, Embed, EmbedContext, EMBEDS},
    Contribution,
};

#[derive(Clone)]
pub(crate) struct RecordPanel {
    pub(crate) id: String,
    pub(crate) embed: &'static str,
    pub(crate) access: Access,
}

pub(crate) fn record_panels() -> bilibi_module_registry::Result<Vec<RecordPanel>> {
    let mut panels = Vec::new();
    for c in inventory::iter::<Contribution>
        .into_iter()
        .filter(|c| c.consumer == EMBEDS)
    {
        let e = c.get::<Embed>()?;
        if matches!(
            e.context,
            EmbedContext::Record {
                kind: "core/product"
            }
        ) {
            panels.push(RecordPanel {
                id: format!("product-panel-{}", c.id.replace(['.', '/'], "-")),
                embed: c.id,
                access: e.access,
            });
        }
    }
    panels.sort_by(|a, b| a.embed.cmp(b.embed));
    Ok(panels)
}
