use bilibi_agent::{AgentAccess, AgentClaims, OAuthError};
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity};
use bilibi_database::Error;
use bilibi_tenancy::ProofFuture;
use tokio_postgres::Transaction;

/// Reproves the walkthrough's AI connection on the operation's transaction.
pub(super) struct AgentAuthority<'a> {
    pub access: &'a AgentAccess,
    pub claims: &'a AgentClaims,
    pub trace: &'static str,
}

impl PlanAuthority for AgentAuthority<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, self.claims, true, self.trace, None)
                .await
                .map_err(|error| match error {
                    OAuthError::Other(error) => error,
                    _ => Error::Unauthorized,
                })?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("agent-connection:{}", self.claims.connection),
            })
        })
    }
}
