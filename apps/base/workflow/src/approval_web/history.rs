//! The History of the approval pages.
use super::*;
use bilibi_authz::history::{HistoryOwner, Reader, Shows, Trail, TrailSet};
use bilibi_tenancy::{PartyProofs, ProofFuture};
use std::{collections::BTreeMap, sync::OnceLock};

bilibi_authz::page_history!(
    "base/workflow",
    SERVICE,
    ["inbox", "detail", "exceptions"],
    Shows::None("A request lists its own decisions, and a decision is never edited.")
);
bilibi_authz::page_history!(
    "base/workflow",
    SERVICE,
    ["cover"],
    Shows::None("The page lists every cover arrangement, ended ones included.")
);
bilibi_authz::page_history!(
    "base/workflow",
    SERVICE,
    ["rules"],
    Shows::Owner {
        owner: &RulesHistory,
        query: &["company"],
    }
);

static RULES: OnceLock<(Arc<Engine>, Arc<PartyProofs>)> = OnceLock::new();
pub(crate) fn bind(
    engine: Arc<Engine>,
    parties: Arc<PartyProofs>,
) -> bilibi_module_registry::Result<()> {
    RULES.set((engine, parties)).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate approval rules history".into())
    })
}

/// The History of a company's approval rules: the company the page shows, and
/// the kinds of approval whose rules the reader may publish there.
struct RulesHistory;
impl HistoryOwner for RulesHistory {
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        address: &'a BTreeMap<String, String>,
        reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let (engine, parties) = RULES.get().ok_or(Error::Internal)?;
            let client = db.get().await?;
            let mut sets = Vec::new();
            let mut admitted = false;
            for (_, case) in engine.registry.approval_cases.values() {
                let mut keys = vec![case.policy_capability];
                if reader == Reader::Auditor {
                    keys.push(VIEW);
                }
                let companies: Vec<i64> = parties
                    .work_organisations(&**client, scope, &keys)
                    .await?
                    .iter()
                    .map(|company| company.id.get())
                    .collect();
                let picked = address
                    .get("company")
                    .and_then(|company| company.parse().ok())
                    .or_else(|| scope.current_company().map(|company| company.get()));
                let company = match (picked, companies.as_slice()) {
                    (Some(company), _) if companies.contains(&company) => company,
                    (None, [only]) => *only,
                    _ => continue,
                };
                if reader == Reader::Editor
                    && !bilibi_authz::holds(&**client, scope, case.policy_capability).await?
                {
                    continue;
                }
                admitted = true;
                // A change does not say its company; the published version does.
                let versions = client
                    .query(
                        "SELECT id FROM base_workflow_approval_policies WHERE tenant_id=$1 AND company_id=$2 AND case_key=$3 ORDER BY version DESC LIMIT 60",
                        &[&scope.tenant(), &company, &case.key],
                    )
                    .await?;
                sets.extend(versions.iter().map(|version| {
                    TrailSet::new("workflow.approval_policy", case.label, &[])
                        .of(version.get::<_, i64>(0))
                }));
            }
            // A policy nobody saved yet still has the History.
            Ok(admitted.then(|| Trail::listing(sets)))
        })
    }
}
