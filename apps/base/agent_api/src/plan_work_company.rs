//! Keep the workplace used by write owners separate from the company
//! inferred for display on a deskless plan or `hello` (ADR 19).
use crate::{plans::PlannedOperation, Error, Handler, Registry, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::{reaches_work_company, PartyProofs, ReadClient, Scope};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use tokio_postgres::Transaction;

/// The workplace used by owners, never the display-only inference below.
/// Keep a deskless review distinct from one that has yet to choose a desk.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) struct Workplace {
    pub(crate) tenant: i64,
    pub(crate) company: Option<OrganisationId>,
}

impl Workplace {
    pub(crate) fn capture(scope: &Scope) -> Self {
        Self {
            tenant: scope.tenant(),
            company: scope.current_company(),
        }
    }

    pub(crate) fn load(value: Option<Value>) -> Result<Self> {
        value
            .and_then(|v| serde_json::from_value(v).ok())
            .ok_or_else(replan)
    }
}

pub(crate) fn replan() -> Error {
    crate::invalid(
        "company_id",
        "This change cannot use its company now. Ask your AI for a new review.",
    )
}

#[derive(Clone, Copy)]
pub(crate) enum WorkplaceSource<'a> {
    Current,
    Plan(Workplace),
    Card(&'a str),
}

impl WorkplaceSource<'_> {
    pub(crate) async fn resolve(
        self,
        tx: &Transaction<'_>,
        registry: &Registry,
        scope: &Scope,
        credential_scope: &Scope,
        operations: &[PlannedOperation],
    ) -> Result<Option<OrganisationId>> {
        // ADR 19: a write needs no desk. A company named on the record (or
        // the session's desk, for a write that acts there) is re-proved so
        // the owner sees it as the plan's workplace; with neither, the plan
        // runs on the tenant and an owner whose record belongs to one
        // company refuses in its own preview.
        let desk = self.selected(tx, scope).await?;
        let has_selection = desk.is_some()
            || (scope.current_company().is_none() && scope.withheld_company().is_none());
        let mut workplace = None;
        for op in operations {
            let owner = registry
                .operations
                .get(op.key.as_str())
                .and_then(|registered| match registered.definition.handler {
                    Handler::SafeWrite(owner) => Some(owner),
                    _ => None,
                });
            // A withheld company leaves no selected one, so the step's named
            // company is where the plan works.
            let selected =
                has_selection && owner.is_some_and(|owner| owner.uses_selected_work_company());
            let requested = if selected {
                if scope.current_company() != credential_scope.current_company() {
                    return Err(bilibi_database::Error::Conflict.into());
                }
                desk
            } else {
                if owner.is_some_and(|owner| owner.reduces_agent_permission()) {
                    continue;
                }
                let Some(company) = op
                    .input
                    .get("company_id")
                    .and_then(Value::as_i64)
                    .and_then(|id| OrganisationId::new(id).ok())
                else {
                    continue;
                };
                if !reaches_work_company(tx, scope, company).await? {
                    continue;
                }
                Some(company)
            };
            if workplace.is_some_and(|selected| selected != requested) {
                return Err(Error::InvalidInput(std::collections::BTreeMap::from([(
                    "operations".into(),
                    vec!["must use one workplace per plan".into()],
                )])));
            }
            workplace = Some(requested);
        }
        let company = workplace.unwrap_or(desk);
        // An ordinary plan already resolved its inputs. A change in reach
        // must not select a different workplace on a later proof.
        if matches!(self, Self::Plan(reviewed) if reviewed.company != company)
            || (company.is_none() && scope.current_company().is_some())
        {
            return Err(replan());
        }
        Ok(company)
    }

    async fn selected(self, tx: &Transaction<'_>, scope: &Scope) -> Result<Option<OrganisationId>> {
        let reviewed = match self {
            Self::Current => return Ok(scope.current_company()),
            Self::Plan(workplace) => workplace,
            Self::Card(id) => {
                let agent = scope.agent().ok_or(Error::Forbidden)?;
                let session = agent
                    .browser_session_fingerprint()
                    .ok_or(Error::Forbidden)?;
                let row = tx.query_opt(
                    "SELECT card->'workplace' FROM base_agent_api_reviews WHERE tenant_id=$1 AND user_id=$2 AND connection_id=$3 AND browser_session_hash=$4 AND id=$5 AND status IN ('open','refused') AND erased_at IS NULL",
                    &[&scope.tenant(), &scope.user(), &agent.connection(), &session, &id],
                ).await.map_err(bilibi_database::Error::from)?.ok_or(Error::Forbidden)?;
                Workplace::load(row.get(0))?
            }
        };
        if reviewed.tenant != scope.tenant() {
            return Err(replan());
        }
        Ok(reviewed.company)
    }
}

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
