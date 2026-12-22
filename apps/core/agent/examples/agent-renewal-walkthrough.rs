//! Generated AI Connect lifecycle sequences against a disposable migrated database.
//! Set AI_CONNECT_SEED to replay a failure. No credentials are printed.
use bilibi_agent::{AgentAccess, Decision, TokenResponse, CLIENT_ID};
use bilibi_database::{Db, Error};
use bilibi_module_registry::Services;
use bilibi_tenancy::{Authentication, Scope};
use std::sync::Arc;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn connect(db: &mut Db, grants: &AgentAccess, actor: &Scope) -> Result<(i64, TokenResponse)> {
    let start = grants
        .start_device(db, CLIENT_ID, "Sequence walkthrough")
        .await?;
    grants
        .decide(db, actor, &start.user_code, Decision::Approve)
        .await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await?;
    let tokens = grants.exchange(db, CLIENT_ID, &start.device_code).await?;
    let id = db
        .get()
        .await?
        .query_one(
            "SELECT max(id) FROM core_agent_connections WHERE agent_id='Sequence walkthrough'",
            &[],
        )
        .await?
        .get(0);
    Ok((id, tokens))
}

async fn check(
    db: &mut Db,
    grants: &AgentAccess,
    id: i64,
    tokens: &TokenResponse,
    enabled: bool,
    ended: bool,
) -> Result<()> {
    let row = db
        .get()
        .await?
        .query_one(
            "SELECT enabled_session_id IS NOT NULL, revoked_at IS NOT NULL FROM core_agent_connections WHERE id=$1",
            &[&id],
        )
        .await?;
    assert_eq!(
        (row.get::<_, bool>(0), row.get::<_, bool>(1)),
        (enabled && !ended, ended)
    );
    let claims = grants.authenticate(db, &tokens.access_token, None).await;
    if ended {
        assert!(claims.is_err());
    } else {
        let claims = claims?;
        assert_eq!(grants.session_switch_on(db, &claims).await?, enabled);
        assert_eq!(
            grants
                .seal(db, &claims, "sequence-check", None)
                .await
                .is_ok(),
            enabled
        );
    }
    Ok(())
}

async fn run(seed: u64) -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_AGENT_RENEWAL").as_deref() != Ok("yes") {
        return Err(Error::Invalid.into());
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut db = pool.open();
    bilibi_walkthrough_fixture::install(&mut db).await?;
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(&mut db, &modules).await?;
    let mut services = Services::default();
    services.provide("bootstrap.independent", Arc::new(pool.independent()))?;
    services.provide("bootstrap.background", Arc::new(pool.background()))?;
    services.provide("bootstrap.composition", Arc::new(bilibi_web::composition()))?;
    services.install(&modules)?;
    let grants = services.get::<AgentAccess>("core/agent.grants")?;
    let auth = services.get::<Authentication>("base/tenancy.authentication")?;
    let session = bilibi_base::session::session_id("sequence-walkthrough");
    db.get().await?.execute("INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,1,1,'walkthrough',now()+interval '24 hours','portable')", &[&session]).await?;
    let actor = auth
        .authenticate(&**db.get().await?, 1, 1, "walkthrough".into())
        .await?;
    let mut rng = seed;
    for sequence in 0..20 {
        let (id, mut current) = connect(&mut db, &grants, &actor).await?;
        let mut enabled = true;
        check(&mut db, &grants, id, &current, enabled, false).await?;
        for step in 0..8 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            match rng % 3 {
                0 => {
                    let old = current;
                    current = grants
                        .refresh(&mut db, CLIENT_ID, &old.refresh_token, None)
                        .await?;
                    assert!((86_399..=86_400).contains(&current.expires_in));
                    check(&mut db, &grants, id, &current, enabled, false).await?;
                    // Age only this spent token, without sleeping through the grace window.
                    db.get().await?.execute("UPDATE core_agent_tokens SET used_at=now()-interval '30 seconds' WHERE connection_id=$1 AND kind='refresh' AND token_hash=sha256(convert_to($2,'UTF8'))", &[&id, &old.refresh_token]).await?;
                    let retry = grants
                        .refresh(&mut db, CLIENT_ID, &old.refresh_token, None)
                        .await?;
                    assert_eq!(
                        (&retry.access_token, &retry.refresh_token),
                        (&current.access_token, &current.refresh_token)
                    );
                }
                _ => {
                    enabled = !enabled;
                    grants.set_enabled(&mut db, &actor, id, enabled).await?;
                }
            }
            check(&mut db, &grants, id, &current, enabled, false)
                .await
                .map_err(|e| format!("sequence {sequence}, step {step}: {e}"))?;
        }
        if sequence % 2 == 0 {
            let old = current;
            current = grants
                .refresh(&mut db, CLIENT_ID, &old.refresh_token, None)
                .await?;
            check(&mut db, &grants, id, &current, enabled, false).await?;
            db.get().await?.execute("UPDATE core_agent_tokens SET used_at=now()-interval '6 minutes' WHERE connection_id=$1 AND kind='refresh' AND token_hash=sha256(convert_to($2,'UTF8'))", &[&id, &old.refresh_token]).await?;
            assert!(grants
                .refresh(&mut db, CLIENT_ID, &old.refresh_token, None)
                .await
                .is_err());
        } else {
            grants.revoke(&mut db, &actor, id).await?;
        }
        check(&mut db, &grants, id, &current, false, true).await?;
        let reason: Option<String> = db
            .get()
            .await?
            .query_one(
                "SELECT end_reason FROM core_agent_connections WHERE id=$1",
                &[&id],
            )
            .await?
            .get(0);
        assert_eq!(
            reason.as_deref(),
            Some(if sequence % 2 == 0 {
                "security_event"
            } else {
                "turned_off"
            })
        );
        let refusal = grants
            .authenticate(&db, &current.access_token, None)
            .await
            .err()
            .ok_or(Error::Internal)?;
        let (Some((refused_id, code)), body) =
            refusal.invalid_token_refusal().ok_or(Error::Internal)?
        else {
            return Err(Error::Internal.into());
        };
        let expected = if sequence % 2 == 0 {
            "refresh_token_reused"
        } else {
            "revoked"
        };
        assert_eq!(refused_id, id);
        assert_eq!(code, format!("connection_ended:{expected}"));
        assert_eq!(body["end_reason"], expected);
        if expected == "revoked" {
            // The person's own Revoke reads as a revoke, never as Switch off.
            assert_eq!(
                body["error_description"],
                "This AI connection ended: you revoked it. Connect again to continue; keep the person's draft."
            );
        }
        assert!(grants
            .refresh(&mut db, CLIENT_ID, &current.refresh_token, None)
            .await
            .is_err());
    }
    // Browser expiry does not end the independently approved connection.
    let (id, tokens) = connect(&mut db, &grants, &actor).await?;
    db.get()
        .await?
        .execute(
            "UPDATE sessions SET expires_at=now()-interval '1 minute' WHERE id=$1",
            &[&session],
        )
        .await?;
    check(&mut db, &grants, id, &tokens, true, false).await?;
    let renewed = grants
        .refresh(&mut db, CLIENT_ID, &tokens.refresh_token, None)
        .await?;
    check(&mut db, &grants, id, &renewed, true, false).await?;
    db.get()
        .await?
        .execute(
            "UPDATE sessions SET expires_at=now()+interval '24 hours' WHERE id=$1",
            &[&session],
        )
        .await?;

    // A disabled account cannot use or spend its grant; reinstatement restores it.
    let (id, tokens) = connect(&mut db, &grants, &actor).await?;
    db.get()
        .await?
        .execute(
            "UPDATE users SET status='disabled' WHERE tenant_id=1 AND id=1",
            &[],
        )
        .await?;
    let claims = grants.authenticate(&db, &tokens.access_token, None).await?;
    assert!(grants
        .seal(&mut db, &claims, "disabled", None)
        .await
        .is_err());
    assert!(grants
        .refresh(&mut db, CLIENT_ID, &tokens.refresh_token, None)
        .await
        .is_err());
    db.get()
        .await?
        .execute(
            "UPDATE users SET status='active' WHERE tenant_id=1 AND id=1",
            &[],
        )
        .await?;
    check(&mut db, &grants, id, &tokens, true, false).await?;
    let renewed = grants
        .refresh(&mut db, CLIENT_ID, &tokens.refresh_token, None)
        .await?;
    check(&mut db, &grants, id, &renewed, true, false).await?;

    let staff_session = bilibi_base::session::session_id("sequence-staff");
    db.get().await?.execute("INSERT INTO sessions(id,tenant_id,user_id,csrf,expires_at,authentication_authority) VALUES($1,1,3,'walkthrough',now()+interval '24 hours','portable')", &[&staff_session]).await?;
    let staff = auth
        .authenticate(&**db.get().await?, 1, 3, "walkthrough".into())
        .await?;
    let (id, tokens) = connect(&mut db, &grants, &staff).await?;
    let reset_token = "sequence-password-reset";
    db.get().await?.execute("INSERT INTO password_reset_tokens(identity_id,token_hash,created_at,expires_at) VALUES((SELECT identity_id FROM users WHERE tenant_id=1 AND id=3),sha256(convert_to($1,'UTF8')),now(),now()+interval '1 hour') ON CONFLICT (identity_id) DO UPDATE SET token_hash=excluded.token_hash,created_at=excluded.created_at,expires_at=excluded.expires_at", &[&reset_token]).await?;
    let users = services.get::<bilibi_user::UserService>("core/user.accounts")?;
    users
        .reset_password(
            &mut db,
            "staff@example.test",
            reset_token,
            "walkthrough-reset-secret",
        )
        .await?;
    check(&mut db, &grants, id, &tokens, false, true).await?;
    let reason: Option<String> = db
        .get()
        .await?
        .query_one(
            "SELECT end_reason FROM core_agent_connections WHERE id=$1",
            &[&id],
        )
        .await?
        .get(0);
    assert_eq!(reason.as_deref(), Some("password_reset"));
    assert!(grants
        .refresh(&mut db, CLIENT_ID, &tokens.refresh_token, None)
        .await
        .is_err());
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let seed = match std::env::var("AI_CONNECT_SEED") {
        Ok(value) => value.parse::<u64>()?,
        Err(_) => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos() as u64,
    };
    eprintln!("AI Connect sequence seed: {seed}");
    run(seed).await
}
