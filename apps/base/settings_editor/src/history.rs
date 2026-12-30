//! The History of the settings page: the settings it shows this reader at the
//! level they picked, and no other setting or level.
use crate::{
    access::{self, GLOBAL, TENANT},
    form::{self, Mode},
    web::Core,
    COMPANY_MANAGE,
};
use bilibi_authz::history::{HistoryOwner, Reader, Shows, Trail, TrailSet};
use bilibi_database::{Db, Error, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_settings::Target;
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

static CORE: OnceLock<Arc<Core>> = OnceLock::new();
pub(crate) fn bind(core: Arc<Core>) -> bilibi_module_registry::Result<()> {
    CORE.set(core).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate settings history binding".into())
    })
}

bilibi_authz::page_history!(
    "base/settings_editor",
    crate::web::PAGES,
    ["global"],
    Shows::Owner {
        owner: &SettingsHistory,
        query: &["company"],
    }
);

struct SettingsHistory;
impl HistoryOwner for SettingsHistory {
    /// The audit permission adds nothing here: a level or a setting the page
    /// does not open to the reader has no History on it either.
    fn trail<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        address: &'a BTreeMap<String, String>,
        _reader: Reader,
    ) -> ProofFuture<'a, Option<Trail>> {
        Box::pin(async move {
            let picked = address.get("company").map_or(GLOBAL, String::as_str);
            match shown(db, scope, picked).await {
                Ok(trail) => Ok(trail),
                Err(Error::Forbidden | Error::NotFound) => Ok(None),
                Err(error) => Err(error),
            }
        })
    }
}

async fn shown(db: &Db, scope: &Scope, picked: &str) -> Result<Option<Trail>> {
    let core = CORE.get().ok_or(Error::Internal)?;
    let client = db.get().await?;
    let operator = access::is_operator_manager(&**client, scope).await?;
    let target = match picked {
        GLOBAL if operator => Target::Global,
        TENANT if operator => Target::Tenant,
        id => {
            let id = id
                .parse()
                .ok()
                .and_then(|id| OrganisationId::new(id).ok())
                .ok_or(Error::NotFound)?;
            Target::Company(id)
        }
    };
    let mode = match target {
        Target::Company(id) if operator => {
            core.parties
                .organisation_target(&**client, scope, id, COMPANY_MANAGE)
                .await?;
            Mode::Operator
        }
        Target::Company(id) => {
            let (_, proved) = access::prove_delegated_company(
                &**client,
                &core.settings,
                &core.parties,
                scope,
                id,
            )
            .await?;
            Mode::Delegated(proved)
        }
        _ => Mode::Operator,
    };
    let plan = form::plan(
        &**client,
        &core.settings,
        scope,
        target,
        mode,
        &core.choices,
    )
    .await?;
    let (level, id) = match target {
        Target::Company(id) => ("company", Some(id.get())),
        Target::Tenant => ("tenant", None),
        _ => ("global", None),
    };
    let sets = plan
        .fields
        .iter()
        .map(|field| {
            let set = TrailSet::new("base/settings", field.editor.label, &[])
                .holding("scope", level)
                .holding("key", field.key);
            match id {
                Some(id) => set.holding("scope_id", Value::from(id)),
                None => set,
            }
        })
        .collect();
    Ok(Trail::sets(sets))
}
