//! Who is looking at a page, proved once and asked for every page, panel or
//! hit it may show. Display only: a route, a panel and an operation each
//! authorize again when used.
use crate::effective_capabilities;
use bilibi_database::{Error, Result};
use bilibi_module_registry::{
    contributions::{Access, Embed, EmbedContext, Viewer, EMBEDS},
    Contribution,
};
use bilibi_tenancy::Scope;
use bilibi_ui::page::PanelSpec;
use std::collections::{BTreeSet, HashMap};
use tokio_postgres::GenericClient;

/// The proved answers [`Access::admits`] reads for one reader.
#[derive(Clone, Debug)]
pub struct ProvenViewer {
    pub capabilities: BTreeSet<&'static str>,
    pub operator: bool,
    pub owner: bool,
}
impl ProvenViewer {
    /// Everything the reader holds, with both the operator and owner proofs.
    pub async fn prove(client: &impl GenericClient, scope: &Scope) -> Result<Self> {
        Self::with_proofs(client, scope, (true, true)).await
    }
    /// The same, running the operator and owner proofs only when one of
    /// `accesses` asks for them. Judge no other access with the answer.
    pub async fn prove_for(
        client: &impl GenericClient,
        scope: &Scope,
        accesses: impl IntoIterator<Item = Access>,
    ) -> Result<Self> {
        Self::with_proofs(client, scope, proofs(accesses)).await
    }
    async fn with_proofs(
        client: &impl GenericClient,
        scope: &Scope,
        (operator, owner): (bool, bool),
    ) -> Result<Self> {
        let sql = client.client();
        Ok(Self {
            capabilities: effective_capabilities(client, scope).await?,
            operator: operator && proven(bilibi_tenancy::prove_operator(sql, scope).await)?,
            owner: owner && proven(bilibi_tenancy::prove_owner(sql, scope).await)?,
        })
    }
    pub fn viewer(&self) -> Viewer<'_> {
        Viewer {
            capabilities: &self.capabilities,
            operator: self.operator,
            owner: self.owner,
        }
    }
    /// Whether to show this reader what `access` guards.
    pub fn admits(&self, access: Access) -> bool {
        access.admits(&self.viewer())
    }
}

/// A refusal is an answer; any other error is a failure to ask.
fn proven<T>(proof: Result<T>) -> Result<bool> {
    match proof {
        Ok(_) => Ok(true),
        Err(Error::Forbidden) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether any of `accesses` asks for the operator, and for the owner.
fn proofs(accesses: impl IntoIterator<Item = Access>) -> (bool, bool) {
    accesses
        .into_iter()
        .fold((false, false), |(operator, owner), access| {
            match access.base() {
                Access::Operator | Access::OperatorCapability(_) => (true, owner),
                Access::Owner => (operator, true),
                _ => (operator, owner),
            }
        })
}

/// A panel another module contributes to one kind of record page, so the
/// page's owner depends on none of them.
#[derive(Clone, Debug)]
pub struct RecordPanel {
    /// The element ID the page places and the host mounts into.
    pub anchor: String,
    pub slot: &'static str,
    pub embed: &'static str,
    pub access: Access,
}
impl RecordPanel {
    /// What the host mounts at the anchor. `path` is an address, not proof:
    /// the panel reads and authorizes the record itself.
    pub fn spec(&self, path: HashMap<String, String>) -> PanelSpec {
        PanelSpec {
            id: self.anchor.clone(),
            embed: self.embed.to_owned(),
            path,
            query: HashMap::new(),
        }
    }
}

/// The panels contributed for exactly the record kind `kind`, by embed ID,
/// anchored as `<prefix>-<embed ID>`. An owner reads them once, in its service
/// factory: the installed catalog is published only after the factories run.
pub fn record_panels(kind: &str, prefix: &str) -> bilibi_module_registry::Result<Vec<RecordPanel>> {
    let mut panels = Vec::new();
    for entry in inventory::iter::<Contribution>
        .into_iter()
        .filter(|entry| entry.consumer == EMBEDS)
    {
        let embed = entry.get::<Embed>()?;
        if matches!(embed.context, EmbedContext::Record { kind: of } if of == kind) {
            panels.push(RecordPanel {
                anchor: format!("{prefix}-{}", entry.id.replace(['.', '/'], "-")),
                slot: embed.slot,
                embed: entry.id,
                access: embed.access,
            });
        }
    }
    panels.sort_by(|a, b| a.embed.cmp(b.embed));
    Ok(panels)
}

/// The panels this reader may see. The host authorizes each again on mount,
/// event and refresh; this only decides whether the page places its anchor.
pub async fn admitted_panels<'a>(
    client: &impl GenericClient,
    scope: &Scope,
    panels: &'a [RecordPanel],
) -> Result<Vec<&'a RecordPanel>> {
    if panels.is_empty() {
        return Ok(Vec::new());
    }
    let accesses = panels.iter().map(|panel| panel.access);
    let viewer = ProvenViewer::prove_for(client, scope, accesses).await?;
    Ok(panels
        .iter()
        .filter(|panel| viewer.admits(panel.access))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_refusal_is_a_no() {
        assert!(matches!(proven(Ok(())), Ok(true)));
        assert!(matches!(proven::<()>(Err(Error::Forbidden)), Ok(false)));
        for error in [Error::Unauthorized, Error::NotFound, Error::Internal] {
            assert!(proven::<()>(Err(error)).is_err());
        }
    }

    #[test]
    fn each_access_asks_for_the_proof_it_needs() {
        const OPERATOR: Access = Access::Operator;
        let stepped = Access::StepUp {
            operation: "change",
            inner: &OPERATOR,
        };
        for access in [OPERATOR, Access::OperatorCapability("a"), stepped] {
            assert_eq!(proofs([access]), (true, false));
        }
        assert_eq!(proofs([Access::Owner]), (false, true));
        assert_eq!(proofs([Access::Owner, OPERATOR]), (true, true));
        let plain = [
            Access::SignedIn,
            Access::Capability("a"),
            Access::AnyOf(&["a"]),
            Access::Portal("a"),
        ];
        assert_eq!(proofs(plain), (false, false));
    }
}
