//! The platform operator's scope for another tenant's setup (ADR 36): sealed
//! here, decided by Authz, attributed by `Scope::mutation_context`.
use crate::{prove_operator, AccountKind, Actor, Authentication, ProofClient, Scope};
use bilibi_database::{Error, Result};

/// Why a suspended tenant's setup cannot be changed from the operator console.
pub const SUSPENDED_SETUP: &str =
    "This tenant is suspended. Reactivate it before changing its setup.";
impl Authentication {
    /// Seals a scope that runs `tenant`'s setup for the platform operator
    /// from the operator's own console, with no membership there (ADR 36).
    /// The operator's standing is proved live on `client`; `tenant` must be
    /// another live, active tenant. The actor is the operator's account with
    /// no Person, company or desk in `tenant`; Authz admits only that tenant's
    /// setup capabilities, decided on the operator's own grants, so its
    /// business data stays closed. Agent facet, channel and a presented
    /// step-up code are the operator's. Refuses an impersonated session, a
    /// system principal, a customer and a scope that is already a setup scope.
    /// Like every scope it proves one unit of work: seal it again per request.
    pub async fn for_tenant_setup(
        &self,
        client: &dyn ProofClient,
        operator: &Scope,
        tenant: i64,
    ) -> Result<Scope> {
        if operator.setup.is_some() || operator.impersonator.is_some() {
            return Err(Error::Forbidden);
        }
        if tenant <= 0 {
            return Err(Error::NotFound);
        }
        if tenant == operator.tenant {
            return Err(Error::Invalid);
        }
        let proof = prove_operator(client, operator).await?;
        let fresh = proof.scope;
        let row = client
            .query_opt(
                "SELECT name,status FROM tenants WHERE id=$1 AND deleted_at IS NULL",
                &[&tenant],
            )
            .await?
            .ok_or(Error::NotFound)?;
        if row.get::<_, &str>(1) != "active" {
            return Err(Error::refused(SUSPENDED_SETUP));
        }
        Ok(Scope {
            tenant,
            actor: Actor {
                user: fresh.actor.user,
                kind: AccountKind::Staff,
                person: None,
                organisation: None,
                affiliation: None,
                principal: None,
            },
            agent: fresh.agent.clone(),
            impersonator: None,
            authentication: self.clone(),
            job: fresh.job,
            step_up: fresh.step_up.clone(),
            deletion_phrase: fresh.deletion_phrase.clone(),
            sign_in: None,
            company: None,
            pinned_company: None,
            withheld: None,
            tenant_name: row.get(0),
            user_name: fresh.user_name.clone(),
            email: fresh.email.clone(),
            csrf: fresh.csrf.clone(),
            setup: Some(Box::new(fresh)),
        })
    }
}
