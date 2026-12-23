//! Route, picker and per-target authorization for `/system/settings` and
//! `base.settings_editor.company.*`.
//!
//! Platform operators with `base.settings.global.manage` keep full access.
//! Staff without `base.settings.global.manage` may open `/system/settings` and
//! use `base.settings_editor.company.*` only for operating companies where Core
//! Company's `authorize_work_target` (`PartyProofs::work_target`) proves a live
//! grant of at least one setting's declared `manage_capability`. A desk is not
//! a grant.
use crate::{form::Field, COMPANY_MANAGE, GLOBAL_MANAGE};
use bilibi_authz::{
    authorize_company_proof, authorize_operator, authorize_proof, decide_company_proof,
    effective_grants_in_company, holds_proof,
};
use bilibi_database::{Error, MutationTransaction, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_settings::Settings;
use bilibi_tenancy::{NamedOrganisation, PartyProofs, Scope};
use std::collections::BTreeSet;
use tokio_postgres::GenericClient;

pub(crate) fn platform_denied() -> String {
    bilibi_ui::forbidden_server_owner("manage platform settings")
}
pub(crate) fn company_denied() -> String {
    bilibi_ui::forbidden("manage this company's settings")
}
pub(crate) const COMPANY_ARCHIVED: &str =
    "This company is archived and read-only, so its settings were not changed.";

/// The scope picker's values besides a company id.
pub(crate) const GLOBAL: &str = "global";
pub(crate) const TENANT: &str = "tenant";
pub(crate) const GLOBAL_LABEL: &str = "Global";
pub(crate) const TENANT_LABEL: &str = "This tenant";

/// The picked settings scope. A company is an id, never a proof.
pub(crate) enum Picked {
    Global,
    /// The actor's own tenant: the defaults its companies inherit.
    Tenant,
    Company(NamedOrganisation),
}
impl Picked {
    /// The picker's value: `global`, `tenant` or the company id.
    pub(crate) fn value(&self) -> String {
        match self {
            Picked::Global => GLOBAL.into(),
            Picked::Tenant => TENANT.into(),
            Picked::Company(company) => company.id.get().to_string(),
        }
    }
    pub(crate) fn company(&self) -> Option<&NamedOrganisation> {
        match self {
            Picked::Company(company) => Some(company),
            _ => None,
        }
    }
    /// The scope as the picker and the Applies to column name it.
    pub(crate) fn label(&self) -> &str {
        match self {
            Picked::Global => GLOBAL_LABEL,
            Picked::Tenant => TENANT_LABEL,
            Picked::Company(company) => &company.name,
        }
    }
    /// The scope's name in audit actions: `settings.<name>.save`, `.restore`.
    pub(crate) fn audit_name(&self) -> &'static str {
        match self {
            Picked::Global => "global",
            Picked::Tenant => "tenant",
            Picked::Company(_) => "company",
        }
    }
}

/// Unlogged check for whether `scope` currently holds operator standing and
/// `base.settings.global.manage`. Never writes a denial row for delegated
/// company administrators.
pub(crate) async fn is_operator_manager(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
) -> Result<bool> {
    if !holds_proof(client, scope, GLOBAL_MANAGE).await? {
        return Ok(false);
    }
    match bilibi_tenancy::prove_operator(client, scope).await {
        Ok(_) => Ok(true),
        Err(Error::Forbidden) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Operating companies where the actor holds at least one delegated setting's
/// `manage_capability` (unlogged, for pickers and default selection). A desk is
/// not required. An archived company stays flagged on
/// `NamedOrganisation::archived` so a picker can leave it out while a read of
/// it still works.
pub(crate) async fn delegated_companies(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    parties: &PartyProofs,
    scope: &Scope,
) -> Result<Vec<NamedOrganisation>> {
    let delegated = settings.definitions().delegated_capabilities();
    if delegated.is_empty() {
        return Ok(Vec::new());
    }
    let keys: Vec<&str> = delegated.iter().copied().collect();
    parties.work_organisations(client, scope, &keys).await
}

/// Picks the default company for a non-operator: prefers `scope.current_company()`
/// when unarchived and manageable, else the first unarchived manageable company,
/// else `scope.current_company()` if archived and manageable, else the first
/// archived manageable company. Proves the chosen company through `work_target`.
pub(crate) async fn default_delegated_company(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    parties: &PartyProofs,
    scope: &Scope,
) -> Result<Option<NamedOrganisation>> {
    let companies = delegated_companies(client, settings, parties, scope).await?;
    let current = scope.current_company();
    let candidate = current
        .and_then(|id| companies.iter().find(|c| c.id == id && !c.archived))
        .or_else(|| companies.iter().find(|c| !c.archived))
        .or_else(|| current.and_then(|id| companies.iter().find(|c| c.id == id)))
        .or_else(|| companies.first());
    let Some(candidate) = candidate else {
        return Ok(None);
    };
    let (proved_company, _) =
        prove_delegated_company(client, settings, parties, scope, candidate.id).await?;
    Ok(Some(proved_company))
}

/// Proves `company` on `client` (a connection or `MutationTransaction::sql()`)
/// for a delegated administrator through `PartyProofs::work_target` (Core
/// Company's `authorize_work_target`: logged live Authz check in `company` and
/// the tenant-bound company fence), returning the named company and the live
/// proved capability set (`manage_capability` keys plus any distinct
/// `editor.capability` keys on those delegated settings). A desk is not a grant.
pub(crate) async fn prove_delegated_company(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    parties: &PartyProofs,
    scope: &Scope,
    company: OrganisationId,
) -> Result<(NamedOrganisation, BTreeSet<&'static str>)> {
    let delegated = settings.definitions().delegated_capabilities();
    if delegated.is_empty() {
        return Err(Error::Forbidden);
    }
    let effective = effective_grants_in_company(client, scope, Some(company.get()))
        .await?
        .allowed;
    let candidates: Vec<&'static str> = delegated
        .iter()
        .copied()
        .filter(|capability| effective.contains(capability))
        .collect();
    if candidates.is_empty() {
        if let Some(&first) = delegated.iter().next() {
            parties.work_target(client, scope, company, first).await?;
        }
        return Err(Error::Forbidden);
    }
    let mut named = None;
    let mut proved = BTreeSet::new();
    for capability in candidates {
        match parties
            .work_target(client, scope, company, capability)
            .await
        {
            Ok(organisation) => {
                named = Some(organisation);
                proved.insert(capability);
            }
            Err(Error::Forbidden) => {}
            Err(error) => return Err(error),
        }
    }
    let Some(named) = named else {
        return Err(Error::Forbidden);
    };
    let mut field_capabilities = BTreeSet::new();
    for owned in settings.definitions().company_delegated() {
        let Some(manage) = owned.setting.manage_capability() else {
            continue;
        };
        if !proved.contains(manage) {
            continue;
        }
        if let Some(field_cap) = owned
            .setting
            .definition()
            .and_then(|definition| definition.editor.as_ref())
            .and_then(|editor| editor.capability)
        {
            if !proved.contains(field_cap) && effective.contains(field_cap) {
                field_capabilities.insert(field_cap);
            }
        }
    }
    for capability in field_capabilities {
        if decide_company_proof(client, scope, capability, Some(company.get()))
            .await?
            .allowed
        {
            proved.insert(capability);
        }
    }
    Ok((named, proved))
}

/// Logged admission for `/system/settings` and its `/live` WebSocket frames:
/// admits a platform operator with `base.settings.global.manage`, or a staff
/// account proven through `work_target` to hold a delegated setting capability
/// in at least one reachable company. Logs one denial on `GLOBAL_MANAGE` when
/// neither applies.
pub async fn admit_page(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    parties: &PartyProofs,
    scope: &Scope,
) -> Result<()> {
    if is_operator_manager(client, scope).await? {
        authorize_operator(client, scope, GLOBAL_MANAGE).await?;
        return Ok(());
    }
    if default_delegated_company(client, settings, parties, scope)
        .await?
        .is_some()
    {
        return Ok(());
    }
    authorize_operator(client, scope, GLOBAL_MANAGE).await?;
    Err(Error::Forbidden)
}

/// Unlogged page-search check for delegated `/system/settings` access when the
/// caller is not already an operator with `GLOBAL_MANAGE`.
pub async fn has_delegated_company(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    parties: &PartyProofs,
    scope: &Scope,
) -> Result<bool> {
    let delegated = settings.definitions().delegated_capabilities();
    if delegated.is_empty() {
        return Ok(false);
    }
    Ok(!delegated_companies(client, settings, parties, scope)
        .await?
        .is_empty())
}

/// Unlogged check for whether `scope` may open `/system/settings?company={company}`
/// for an unarchived company: either as a platform operator with
/// `base.settings.company.manage`, or as a delegated company administrator.
pub async fn may_open_company(
    client: &(impl GenericClient + Sync),
    settings: &Settings,
    parties: &PartyProofs,
    scope: &Scope,
    company: OrganisationId,
) -> Result<bool> {
    match parties.organisation(client, scope, company).await {
        Ok(_) => {}
        Err(Error::Forbidden | Error::NotFound) => return Ok(false),
        Err(error) => return Err(error),
    }
    if is_operator_manager(client, scope).await? {
        return holds_proof(client, scope, COMPANY_MANAGE).await;
    }
    Ok(delegated_companies(client, settings, parties, scope)
        .await?
        .iter()
        .any(|entry| entry.id == company && !entry.archived))
}

/// Rechecks target, desk, unarchived company standing and field capabilities
/// inside the caller's mutation transaction (`tx.sql()`). Returns `Ok(Some(msg))`
/// when a live revocation or archival refuses the write cleanly.
pub(crate) async fn reprove_in_tx(
    tx: &MutationTransaction<'_>,
    settings: &Settings,
    parties: &PartyProofs,
    scope: &Scope,
    company: Option<&NamedOrganisation>,
    fields: &[&Field],
) -> Result<Option<String>> {
    if is_operator_manager(tx.sql(), scope).await? {
        if let Err(error) = authorize_operator(tx.sql(), scope, GLOBAL_MANAGE).await {
            return match error {
                Error::Forbidden => Ok(Some(platform_denied())),
                error => Err(error),
            };
        }
        let company_id = match company {
            None => None,
            Some(company) => {
                match parties
                    .organisation_target(tx.sql(), scope, company.id, COMPANY_MANAGE)
                    .await
                {
                    Ok(_) => {}
                    Err(Error::Forbidden) => return Ok(Some(company_denied())),
                    Err(error) => return Err(error),
                }
                match parties.organisation(tx.sql(), scope, company.id).await {
                    Ok(_) => {}
                    Err(Error::Forbidden) => return Ok(Some(COMPANY_ARCHIVED.into())),
                    Err(error) => return Err(error),
                }
                Some(company.id.get())
            }
        };
        for field in fields {
            if let Some(capability) = field.editor.capability {
                let result = match company_id {
                    Some(id) => authorize_company_proof(tx.sql(), scope, id, capability).await,
                    None => authorize_proof(tx.sql(), scope, capability).await,
                };
                match result {
                    Ok(_) => {}
                    Err(Error::Forbidden) => return Ok(Some(company_denied())),
                    Err(error) => return Err(error),
                }
            }
        }
        return Ok(None);
    }
    let Some(company) = company else {
        return Ok(Some(platform_denied()));
    };
    let proved = match prove_delegated_company(tx.sql(), settings, parties, scope, company.id).await
    {
        Ok((_, proved)) => proved,
        Err(Error::Forbidden) => return Ok(Some(company_denied())),
        Err(error) => return Err(error),
    };
    match parties.organisation(tx.sql(), scope, company.id).await {
        Ok(_) => {}
        Err(Error::Forbidden) => return Ok(Some(COMPANY_ARCHIVED.into())),
        Err(error) => return Err(error),
    }
    for field in fields {
        let Some(manage) = field.manage_capability else {
            return Ok(Some(company_denied()));
        };
        if !proved.contains(manage)
            || field
                .editor
                .capability
                .is_some_and(|capability| !proved.contains(capability))
        {
            return Ok(Some(company_denied()));
        }
    }
    Ok(None)
}
