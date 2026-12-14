//! Reports the operating company an agent plan works in when the scope carries
//! no selected desk (ADR 19), without mutating `Scope::current_company`.
use crate::{plans::PlannedOperation, Handler, Registry, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::{PartyProofs, Scope};
use serde_json::Value;
use tokio_postgres::Transaction;

/// The `work_company_id` shown in a plan preview: the proved desk on `scope`
/// when present, else the single authorized operating company named by the
/// steps' `company_id` inputs, else the sole operating company the caller's
/// role reaches for every step. Never widens `Scope::current_company` and never
/// reports a trading partner, an unauthorized company or an ambiguous choice.
pub(crate) async fn resolve_work_company_id(
    registry: &Registry,
    parties: &PartyProofs,
    tx: &Transaction<'_>,
    scope: &Scope,
    operations: &[PlannedOperation],
) -> Result<Option<i64>> {
    if let Some(company) = scope.current_company() {
        return Ok(Some(company.get()));
    }
    if scope.agent().is_none() || scope.setup_operator().is_some() || operations.is_empty() {
        return Ok(None);
    }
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
        let companies = parties
            .work_organisations(tx, scope, &[registered.definition.capability])
            .await?;
        if let Some(company) = op
            .input
            .get("company_id")
            .and_then(Value::as_i64)
            .and_then(|id| OrganisationId::new(id).ok())
        {
            saw_named = true;
            if !companies.iter().any(|candidate| candidate.id == company) {
                return Ok(None);
            }
            if named.is_some_and(|existing| existing != company) {
                return Ok(None);
            }
            named = Some(company);
        } else if sole_ok {
            match companies.as_slice() {
                [only] => {
                    if sole.is_some_and(|existing| existing != only.id) {
                        sole_ok = false;
                    } else {
                        sole = Some(only.id);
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
