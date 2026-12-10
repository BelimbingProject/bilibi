//! A tenant-setup scope's decisions (ADR 36): the operator console runs a
//! tenant's setup capabilities and nothing else.
use crate::{vocabulary, Decision, Judged, Reach, LIVE_TENANT_SQL};
use bilibi_database::Result;
use bilibi_tenancy::{ProofClient, Scope};

/// A tenant-setup scope's decision (ADR 36): a capability the vocabulary
/// marks as tenant setup, in a live tenant, while the operator holds
/// `admin.tenancy.tenant.setup.manage` in the operator tenant, decided on the
/// operator's own grants (direct deny wins there). Every other capability is
/// the tenant's business data and is denied before any grant is read.
pub(crate) async fn judgement(
    client: &dyn ProofClient,
    scope: &Scope,
    operator: &Scope,
    key: &str,
) -> Result<Judged> {
    let denied = |reason| Judged {
        decision: Decision::deny(reason),
        via: None,
        reach: Reach::All,
    };
    let Some(cap) = vocabulary()?.capabilities.get(key) else {
        return Ok(denied("denied_unknown_capability"));
    };
    if !cap.definition.setup {
        return Ok(denied(BUSINESS_DATA));
    }
    if client
        .query_opt(LIVE_TENANT_SQL, &[&scope.tenant()])
        .await?
        .is_none()
    {
        return Ok(denied("denied_invalid_actor_context"));
    }
    let gate = Box::pin(crate::user_judgement(
        client,
        operator,
        bilibi_tenancy::SETUP,
        None,
        false,
    ))
    .await?;
    Ok(if gate.decision.allowed {
        Judged {
            decision: Decision::allow(OPERATOR_SETUP),
            via: None,
            reach: Reach::All,
        }
    } else {
        denied(gate.decision.reason)
    })
}
/// The reason a tenant-setup scope is refused a business capability.
pub const BUSINESS_DATA: &str = "denied_tenant_business_data";
/// The reason a tenant-setup scope is allowed a setup capability.
pub const OPERATOR_SETUP: &str = "operator_setup";
