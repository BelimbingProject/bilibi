//! Manual standing proof on an explicitly disposable database, using genuine
//! OAuth grants obtained from the running /api/v1 edge. No test runner or
//! fabricated Scope. Owner standing per ADR 01.
//! Pass BILIBI_OWNER_ACCESS_TOKEN and BILIBI_OTHER_ACCESS_TOKEN privately in
//! the environment; output contains outcomes only, never credentials.
use bilibi_core::agent::AgentAccess;
use bilibi_tenancy::{prove_operator, prove_owner};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("BILIBI_AGENT_DEMO").as_deref() != Ok("disposable") {
        return Err("requires BILIBI_AGENT_DEMO=disposable".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let app = bilibi_web::App::new(&pool, &std::env::var("APP_ORIGIN")?)?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let owner_claims = access
        .authenticate(db, &std::env::var("BILIBI_OWNER_ACCESS_TOKEN")?, None)
        .await?;
    let other_claims = access
        .authenticate(db, &std::env::var("BILIBI_OTHER_ACCESS_TOKEN")?, None)
        .await?;
    let owner = access
        .seal(db, &owner_claims, "owner-standing-proof", None)
        .await?;
    let other = access
        .seal(db, &other_claims, "other-standing-proof", None)
        .await?;
    let client = db.get_mut().await?;
    println!(
        "owner agent proves owner: {}",
        prove_owner(&**client, &owner).await.is_ok()
    );
    println!(
        "non-operator agent proves owner: {}",
        prove_owner(&**client, &other).await.is_ok()
    );
    println!(
        "non-operator agent proves operator: {}",
        prove_operator(&**client, &other).await.is_ok()
    );
    let tx = client.transaction().await?;
    tx.execute(
        "DELETE FROM user_bootstrap WHERE tenant_id=$1 AND user_id=$2",
        &[&owner.tenant(), &owner.user()],
    )
    .await?;
    println!(
        "cached scope after receipt removal proves owner: {}",
        prove_owner(&*tx, &owner).await.is_ok()
    );
    tx.rollback().await?;
    println!(
        "restored receipt proves owner: {}",
        prove_owner(&**client, &owner).await.is_ok()
    );
    let token = std::env::var("BILIBI_IMPERSONATOR_SESSION")?;
    let browser = app.security.guard(db, &token).await?;
    let request = bilibi_base::audit::RequestInfo::default();
    app.user
        .impersonate(db, &token, &browser.csrf, owner.user(), &request)
        .await?;
    let impersonated = app.security.guard(db, &token).await?;
    println!(
        "impersonated owner proves owner: {}",
        prove_owner(&**db.get_mut().await?, &impersonated)
            .await
            .is_ok()
    );
    app.user
        .leave_impersonation(db, &token, &impersonated.csrf, &request)
        .await?;
    let tx = db.get_mut().await?.transaction().await?;
    tx.execute("UPDATE core_agent_connections SET revoked_at=now() WHERE tenant_id=$1 AND user_id=$2 AND id=$3", &[&owner.tenant(),&owner.user(),&owner.agent().ok_or("missing agent")?.connection()]).await?;
    println!(
        "cached scope after grant revocation proves owner: {}",
        prove_owner(&*tx, &owner).await.is_ok()
    );
    println!(
        "cached scope after grant revocation proves operator: {}",
        prove_operator(&*tx, &owner).await.is_ok()
    );
    tx.rollback().await?;
    Ok(())
}
