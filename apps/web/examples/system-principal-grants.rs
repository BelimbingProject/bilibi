//! Manual proof of shared, reviewed principal administration on a disposable DB.
//! Run after migrate and seed-production in Dev, alongside the private app:
//! BILIBI_PRINCIPAL_PROOF=disposable cargo run -p bilibi-web --example system-principal-grants
//! No unit-test runner, invented identities, credentials or codes in output.
use bilibi_agent_api::plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans};
use bilibi_authz::{effective_system, grants::Grants, SystemScope};
use bilibi_database::Db;
use bilibi_database::Error;
use bilibi_queue::Queue;
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::json;
use tokio_postgres::Transaction;

const PRINCIPAL: &str = "media-scanner";
const CAPABILITY: &str = "media.file.scan";
const SET: &str = "base.authz_agent.system_principal.set";
struct Browser<'a> {
    app: &'a bilibi_web::App,
    token: &'a str,
}
impl PlanAuthority for Browser<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self.app.security.sessions.hold(tx, self.token).await?;
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("browser:{}", self.token),
            })
        })
    }
}
fn operation(principal: &str, key: &str, rule: &str, expected: &str) -> PlannedOperation {
    PlannedOperation {
        key: SET.into(),
        input: json!({"principal":principal,"capability":key,"rule":rule,"expected_rule":expected}),
    }
}
fn change(rule: &str, expected: &str) -> [PlannedOperation; 1] {
    [operation(PRINCIPAL, CAPABILITY, rule, expected)]
}
async fn state(db: &Db, label: &str) -> Result<(), Box<dyn std::error::Error>> {
    let client = db.get().await?;
    for tenant in [1, 2] {
        let current = effective_system(&**client, tenant, PRINCIPAL).await?;
        let audit:i64 = client.query_one("SELECT count(*) FROM base_audit_mutations WHERE tenant_id=$1 AND auditable_type='authz.system_principal'", &[&tenant]).await?.get(0);
        println!(
            "{label}: tenant={tenant} effective={} allow={} deny={} audit={audit}",
            current.allowed.contains(CAPABILITY),
            current.direct_allowed.contains(CAPABILITY),
            current.direct_denied.contains(CAPABILITY)
        );
    }
    Ok(())
}
async fn attempt(
    db: &mut Db,
    plans: &Plans,
    scope: &Scope,
    browser: &Browser<'_>,
    label: &str,
    ops: &[PlannedOperation],
) {
    println!(
        "{label} preview: {:?}",
        plans.preview(db, browser, ops).await
    );
    println!(
        "{label} commit: {:?}",
        plans.commit(db, scope, browser, ops).await
    );
}
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::var("BILIBI_PRINCIPAL_PROOF").as_deref() != Ok("disposable") {
        return Err(Error::Invalid.into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, &std::env::var("APP_ORIGIN")?)?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    let login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let admin = app.security.guard(db, &login.token).await?;
    let browser = Browser {
        app: &app,
        token: &login.token,
    };
    let manager_login = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let manager = app.security.guard(db, &manager_login.token).await?;
    let operator_login = app
        .user
        .login(db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let operator = app.security.guard(db, &operator_login.token).await?;
    let manager_browser = Browser {
        app: &app,
        token: &manager_login.token,
    };
    let registry = app
        .services
        .get::<bilibi_agent_api::Registry>("base/agent_api.registry")?;
    println!(
        "installed access read: {:?}",
        registry
            .read(
                db,
                &admin,
                "base.authz_agent.system_principal.list",
                &json!({})
            )
            .await
    );
    state(db, "initial default access").await?;
    for (rule, expected, label) in [
        ("allow", "clear", "save an allow over the default"),
        ("clear", "allow", "clear the allow"),
    ] {
        attempt(
            db,
            &plans,
            &admin,
            &browser,
            label,
            &[operation(
                bilibi_base::schedule::PRINCIPAL,
                bilibi_base::schedule::TENANT_WORK,
                rule,
                expected,
            )],
        )
        .await;
    }
    attempt(
        db,
        &plans,
        &manager,
        &manager_browser,
        "insufficient authority",
        &change("deny", "clear"),
    )
    .await;
    attempt(
        db,
        &plans,
        &admin,
        &browser,
        "undeclared principal",
        &[operation("not-installed", CAPABILITY, "allow", "clear")],
    )
    .await;
    attempt(
        db,
        &plans,
        &admin,
        &browser,
        "undeclared capability",
        &[operation(
            PRINCIPAL,
            "admin.authz.role.update",
            "allow",
            "clear",
        )],
    )
    .await;
    attempt(
        db,
        &plans,
        &admin,
        &browser,
        "deny the default access",
        &change("deny", "clear"),
    )
    .await;
    state(db, "deny wins and other tenant unchanged").await?;
    // Clearing a deny gives the key back, so revoke authority is not enough.
    for held_back in ["admin.authz.system-principal.grant", CAPABILITY] {
        grants
            .set_direct(
                db,
                &admin,
                admin.user(),
                held_back,
                Some(bilibi_authz::grants::Direct::Deny),
            )
            .await?;
        assert!(
            plans
                .preview(db, &browser, &change("clear", "deny"))
                .await
                .is_ok_and(|review| review["valid"] == false),
            "review clears a deny without {held_back}"
        );
        assert!(
            matches!(
                grants
                    .set_system(db, &admin, PRINCIPAL, CAPABILITY, None)
                    .await,
                Err(Error::Forbidden)
            ),
            "owner clears a deny without {held_back}"
        );
        let listed = registry
            .read(
                db,
                &admin,
                "base.authz_agent.system_principal.list",
                &json!({}),
            )
            .await?;
        assert!(
            listed["result"]["entries"]
                .as_array()
                .is_some_and(|entries| entries.iter().any(|entry| {
                    entry["principal"] == PRINCIPAL
                        && entry["capability"] == CAPABILITY
                        && entry["can_clear"] == false
                })),
            "list offers to clear a deny without {held_back}"
        );
        grants
            .set_direct(db, &operator, admin.user(), held_back, None)
            .await?;
        println!("clearing a deny refused without {held_back}");
    }
    state(db, "refused clear left the deny").await?;
    let vocabulary = bilibi_authz::vocabulary()?;
    assert!(vocabulary.tenant_bounded_principal("base/integration", "integration-reference"));
    assert!(
        !vocabulary.tenant_bounded_principal("base/schedule", bilibi_base::schedule::PRINCIPAL),
        "a principal with a platform key may not receive webhooks"
    );
    assert!(!vocabulary.tenant_bounded_principal("base/media", "integration-reference"));
    println!("webhook principals are their module's own and tenant capabilities only");
    attempt(
        db,
        &plans,
        &admin,
        &browser,
        "allow declared capability",
        &change("allow", "deny"),
    )
    .await;
    let stale = change("clear", "allow");
    println!(
        "review before concurrent change: {:?}",
        plans.preview(db, &browser, &stale).await
    );
    attempt(
        db,
        &plans,
        &admin,
        &browser,
        "concurrent withdrawal",
        &change("deny", "allow"),
    )
    .await;
    println!(
        "stale commit: {:?}",
        plans.commit(db, &admin, &browser, &stale).await
    );
    state(db, "stale review left deny intact").await?;
    attempt(
        db,
        &plans,
        &admin,
        &browser,
        "clear restores default access",
        &change("clear", "deny"),
    )
    .await;
    grants
        .set_direct(
            db,
            &admin,
            admin.user(),
            CAPABILITY,
            Some(bilibi_authz::grants::Direct::Deny),
        )
        .await?;
    attempt(
        db,
        &plans,
        &admin,
        &browser,
        "administrator direct deny",
        &change("allow", "clear"),
    )
    .await;
    grants
        .set_direct(db, &operator, admin.user(), CAPABILITY, None)
        .await?;
    // Disposable configuration only: enable the real host's step-up enforcement,
    // then restore Dev. No policy or credential bypass is added to the product.
    db.get().await?.execute("UPDATE base_settings SET value='\"production\"'::jsonb WHERE key='instance.role' AND tenant_id=0 AND scope_type='global' AND scope_id=0", &[]).await?;
    attempt(
        db,
        &plans,
        &admin,
        &browser,
        "step-up required",
        &change("allow", "clear"),
    )
    .await;
    db.get().await?.execute("UPDATE base_settings SET value='\"development\"'::jsonb WHERE key='instance.role' AND tenant_id=0 AND scope_type='global' AND scope_id=0", &[]).await?;
    attempt(
        db,
        &plans,
        &admin,
        &browser,
        "withdraw before queued work",
        &change("deny", "clear"),
    )
    .await;
    let reviewed = change("clear", "deny");
    println!(
        "review before authority withdrawal: {:?}",
        plans.preview(db, &browser, &reviewed).await
    );
    grants
        .set_direct(
            db,
            &admin,
            admin.user(),
            "admin.authz.system-principal.revoke",
            Some(bilibi_authz::grants::Direct::Deny),
        )
        .await?;
    println!(
        "authority withdrawn commit: {:?}",
        plans.commit(db, &admin, &browser, &reviewed).await
    );
    grants
        .set_direct(
            db,
            &operator,
            admin.user(),
            "admin.authz.system-principal.revoke",
            None,
        )
        .await?;
    let mut foreign = change("allow", "deny");
    foreign[0].input["tenant_id"] = json!(2);
    println!(
        "caller-supplied tenant refused: {:?}",
        plans.preview(db, &browser, &foreign).await
    );
    let queue = app.services.get::<Queue>("base/queue.store")?;
    let client = db.get_mut().await?;
    let system = SystemScope::rehydrate(&**client, admin.tenant(), Some(PRINCIPAL)).await?;
    let mut tx = app
        .mutations
        .begin(
            client,
            system.mutation_context("authz.principal-proof.enqueue"),
        )
        .await?;
    let job = queue
        .enqueue_system(
            &mut tx,
            &system,
            "base/media-scan",
            json!({"asset_id":i64::MAX,"generation":0}),
        )
        .await?;
    tx.commit().await?;
    db.release();
    println!(
        "Queue withdrawal proof job={}; the running app must cancel it as actor_refused",
        job.id()
    );
    for _ in 0..20 {
        let client = db.get().await?;
        let row = bilibi_queue::lookup(&**client, admin.tenant(), job.id()).await?;
        println!("queue state={:?} code={:?}", row.state, row.failure_code);
        if row.state.terminal() {
            break;
        }
        db.release();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    state(db, "final retained withdrawal").await?;
    app.user
        .logout(db, &manager_login.token, &manager_login.csrf)
        .await?;
    app.user.logout(db, &login.token, &login.csrf).await?;
    Ok(())
}
