//! Agent reach is exactly what the agent's person holds (grant-all, direct
//! deny and the platform gate as `decide` applies them), with one exception:
//! impersonation, since an agent switching identity would break "the agent
//! acts as its person" in the audit trail.
use bilibi_database::Result;
use bilibi_tenancy::Scope;
use std::collections::BTreeSet;
use tokio_postgres::GenericClient;

/// A signed-in self-service read must enforce visibility in its owner handler.
pub fn read(capability: &str) -> bool {
    capability == crate::SIGNED_IN
        || bilibi_authz::vocabulary::valid_key(capability)
            && matches!(
                capability.rsplit('.').next(),
                Some("view" | "list" | "search" | "download")
            )
}
/// An identity switch: never agent reach, even under grant-all.
pub fn impersonation(capability: &str) -> bool {
    capability.ends_with(".impersonate")
}
/// One fresh snapshot for discovery; no decision-log noise per candidate.
/// Dispatch still performs the normal logged Authz decision independently.
pub async fn capabilities(client: &impl GenericClient, scope: &Scope) -> Result<BTreeSet<String>> {
    Ok(bilibi_authz::effective_capabilities(client, scope)
        .await?
        .into_iter()
        .filter(|key| !impersonation(key))
        .map(str::to_owned)
        .collect())
}

/// A self-service contract acts on the account's own records. A tenant-setup
/// scope (ADR 36) has no account in the tenant it sets up, so it is refused
/// every `SIGNED_IN` contract there.
pub fn signed_in(scope: &Scope) -> bool {
    scope.user() > 0 && scope.principal().is_none() && scope.setup_operator().is_none()
}

pub fn allows(capability: &str, scope: &Scope, capabilities: &BTreeSet<String>) -> bool {
    if capability == crate::SIGNED_IN {
        signed_in(scope)
    } else {
        capabilities.contains(capability)
    }
}
