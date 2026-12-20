//! Jobs that wait for a person (ADR 47). Installing a module is the approval
//! for its automatic work, but not for deleting records for good on a keep
//! period nobody chose: such a job starts once a person presses Enable, or
//! saves how long to keep them.
use crate::Definition;
use bilibi_module_registry::{Catalog, Consumer, Entry, RegistryError, Result};
use std::collections::BTreeMap;

/// Optional contribution keyed by the schedule definition id, from its owner.
pub const DECISIONS: &str = "base/schedule.decisions";

#[derive(Clone, Copy, Debug)]
pub struct Decision {
    /// What the job deletes, completing "Deletes … for good."
    pub deletes: &'static str,
    /// The settings holding the keep periods. Saving all of them is the
    /// decision, so no second switch is asked for.
    pub periods: &'static [&'static str],
}

fn invalid(entry: &Entry, reason: &str) -> RegistryError {
    RegistryError::Contribution(format!(
        "schedule decision {} from {} at {}:{}: {reason}",
        entry.id, entry.provenance.module, entry.provenance.source, entry.provenance.line
    ))
}

fn validate(entries: &[Entry]) -> Result<()> {
    for entry in entries {
        let decision = entry.get::<Decision>()?;
        if decision.deletes.trim().is_empty() || decision.periods.is_empty() {
            return Err(invalid(
                entry,
                "what it deletes and a keep period are required",
            ));
        }
    }
    Ok(())
}
inventory::submit! { Consumer::new::<Decision>(DECISIONS, "base/schedule", validate) }

pub(crate) fn from_catalog(catalog: &Catalog) -> Result<BTreeMap<&'static str, Decision>> {
    let definitions = catalog.entries::<Definition>(crate::DEFINITIONS)?;
    let settings = catalog.entries::<bilibi_settings::Setting>(bilibi_settings::DEFINITIONS)?;
    let mut result = BTreeMap::new();
    for entry in catalog.entries::<Decision>(DECISIONS)? {
        let decision = *entry.get::<Decision>()?;
        if !definitions.iter().any(|definition| {
            definition.id == entry.id && definition.provenance.module == entry.provenance.module
        }) {
            return Err(invalid(entry, "requires a definition owned by this module"));
        }
        if !decision
            .periods
            .iter()
            .all(|period| settings.iter().any(|setting| setting.id == *period))
        {
            return Err(invalid(entry, "a keep period is not an installed setting"));
        }
        result.insert(entry.id, decision);
    }
    Ok(result)
}
