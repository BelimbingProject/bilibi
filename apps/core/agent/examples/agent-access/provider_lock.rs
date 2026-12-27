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
    let scope = grants
        .prove(&tx, claims, true, "provider-lock", None)
        .await?;
    let after = free().await?.is_some();
    // Company 1 asks for no sign-in of its own, so a connection held to
    // another company is not told to sign in there.
    let other_company = bilibi_party_ids::OrganisationId::new(1)?;
    let refusal = bilibi_tenancy::connection_sign_in_refusal(&*tx, &scope, other_company).await?;
    let reached = bilibi_tenancy::reaches_work_company(&*tx, &scope, other_company).await?;
    tx.rollback().await?;
    println!(
        "provider free before the connection is locked: {before}; held after: {}",
        !after
    );
    println!(
        "other company reached: {reached}; sign-in asked for it: {}",
        refusal.is_some()
    );
    if !before || after || reached || refusal.is_some() {
        return Err(Error::Conflict.into());
    }
    Ok(())
}
