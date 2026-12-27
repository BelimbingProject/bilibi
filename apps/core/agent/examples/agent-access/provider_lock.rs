//! SCIM deactivation locks a person's AI connections and then the company
//! provider. A provider-backed request must not hold the provider while it
//! still waits for its own connection, or the two stop each other.
use bilibi_agent::{AgentAccess, AgentClaims};
use bilibi_database::{Db, Error};

/// Proves the connection as a commit does, first before its credential is
/// locked and then after, and asks another session whether the provider is free.
pub(super) async fn check(
    db: &mut Db,
    grants: &AgentAccess,
    claims: &AgentClaims,
    provider: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    let other = bilibi_walkthrough_fixture::checking().await?;
    let free = async || {
        other
            .query_opt(
                "SELECT id FROM user_identity_providers WHERE id=$1 FOR UPDATE SKIP LOCKED",
                &[&provider],
            )
            .await
    };
    let tx = db.get_mut().await?.transaction().await?;
    bilibi_tenancy::suspend_row_locks(&tx).await?;
    grants
        .prove(&tx, claims, false, "provider-lock", None)
        .await?;
    let before = free().await?.is_some();
    bilibi_tenancy::resume_row_locks(&tx).await?;
    grants
        .prove(&tx, claims, true, "provider-lock", None)
        .await?;
    let after = free().await?.is_some();
    tx.rollback().await?;
    println!(
        "provider free before the connection is locked: {before}; held after: {}",
        !after
    );
    if !before || after {
        return Err(Error::Conflict.into());
    }
    Ok(())
}
