//! Reports the operating company an agent plan or `hello` check works in when
//! the scope carries no selected desk (ADR 19), without mutating
//! `Scope::current_company`.
use crate::{plans::PlannedOperation, Handler, Registry, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::{PartyProofs, ReadClient, Scope};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use tokio_postgres::Transaction;

/// The `work_company_id` shown in a plan preview: the proved desk on `scope`
/// when present, else (for a valid deskless agent plan) the single active
/// authorized operating company named by steps that accept a workplace
/// `company_id` (not `uses_selected_work_company` target IDs), else the sole
/// active operating company the caller's role reaches for every step. Never
/// widens `Scope::current_company`, never reports an archived company, a
/// trading partner, an unauthorized company, an ambiguous choice, or a
/// fallback company beside a refused step, nor in place of one withheld for
/// its required sign-in.
pub(crate) async fn resolve_work_company_id(
    registry: &Registry,
    parties: &PartyProofs,
    tx: &Transaction<'_>,
    scope: &Scope,
    operations: &[PlannedOperation],
    valid: bool,
) -> Result<Option<i64>> {
    if let Some(company) = scope.current_company() {
        return Ok(Some(company.get()));
    }
    if !valid
        || scope.withheld_company().is_some()
        || scope.agent().is_none()
        || scope.setup_operator().is_some()
        || operations.is_empty()
    {
        return Ok(None);
    }
    let mut cache: HashMap<&'static str, Vec<OrganisationId>> = HashMap::new();
    let mut named: Option<OrganisationId> = None;
    let mut saw_named = false;
    let mut sole: Option<OrganisationId> = None;
    let mut sole_ok = true;
    for op in operations {
        let Some(registered) = registry.operations.get(op.key.as_str()) else {
            return Ok(None);
        };
        let Handler::SafeWrite(owner) = registered.definition.handler else {
            return Ok(None);
        };
        if owner.reduces_agent_permission() {
            return Ok(None);
        }
        let capability = registered.definition.capability;
        let companies = match cache.get(capability) {
            Some(cached) => cached,
            None => {
                let active: Vec<OrganisationId> = parties
                    .work_organisations(tx, scope, &[capability])
                    .await?
                    .into_iter()
                    .filter(|candidate| !candidate.archived)
                    .map(|candidate| candidate.id)
                    .collect();
                cache.entry(capability).or_insert(active)
            }
        };
        let named_company = (!owner.uses_selected_work_company())
            .then(|| {
                op.input
                    .get("company_id")
                    .and_then(Value::as_i64)
                    .and_then(|id| OrganisationId::new(id).ok())
            })
            .flatten();
        if let Some(company) = named_company {
            saw_named = true;
            if !companies.contains(&company) {
                return Ok(None);
            }
            if named.is_some_and(|existing| existing != company) {
                return Ok(None);
            }
            named = Some(company);
        } else if sole_ok {
            match companies.as_slice() {
                [only] => {
                    if sole.is_some_and(|existing| existing != *only) {
                        sole_ok = false;
                    } else {
                        sole = Some(*only);
                    }
                }
                _ => sole_ok = false,
            }
        }
    }
    if saw_named {
        Ok(named.map(OrganisationId::get))
    } else if sole_ok {
        Ok(sole.map(OrganisationId::get))
    } else {
        Ok(None)
    }
}

/// The `work_company_id` shown by `hello`: the proved desk on `scope` when
/// present, else for a deskless agent connection the sole active operating
/// company its role reaches across registered operation capabilities (never
/// mutating `Scope::current_company` and never failing on missing grants).
pub(crate) async fn resolve_hello_work_company_id(
    registry: &Registry,
    parties: &PartyProofs,
    client: &dyn ReadClient,
    scope: &Scope,
) -> Result<Option<i64>> {
    if let Some(company) = scope.current_company() {
        return Ok(Some(company.get()));
    }
    if scope.withheld_company().is_some()
        || scope.agent().is_none()
        || scope.setup_operator().is_some()
    {
        return Ok(None);
    }
    let keys: Vec<&str> = registry
        .operations
        .values()
        .map(|registered| registered.definition.capability)
        .filter(|capability| *capability != crate::SIGNED_IN)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if keys.is_empty() {
        return Ok(None);
    }
    let active: Vec<OrganisationId> = parties
        .work_organisations(client, scope, &keys)
        .await?
        .into_iter()
        .filter(|candidate| !candidate.archived)
        .map(|candidate| candidate.id)
        .collect();
    Ok(match active.as_slice() {
        [only] => Some(only.get()),
        _ => None,
    })
}
