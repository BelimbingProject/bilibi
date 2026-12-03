//! Browser and AI Connect parity for profile, recovery, direct grants,
//! ownership transfer and notification read state.
//! Run only against a disposable database.
use bilibi_agent_api::{
    page::{Call, PageContracts},
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::{Db, Error};
use bilibi_notifications::{Notice, NotificationBoundary};
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::{json, Value};
use std::time::Duration;
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn ensure(ok: bool, message: &str) -> Result<()> {
    if ok {
        println!("PASS {message}");
        Ok(())
    } else {
        Err(format!("contract violated: {message}").into())
    }
}

fn now_step() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64
        / 30
}

fn code(key: &str) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut secret = Vec::new();
    let (mut buffer, mut bits) = (0u64, 0u32);
    for character in key
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
    {
        let value = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"
            .find(character.to_ascii_uppercase())
            .expect("base32") as u64;
        buffer = buffer << 5 | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            secret.push((buffer >> bits) as u8);
        }
    }
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(&secret).expect("key");
    mac.update(&(now_step() as u64).to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let at = usize::from(digest[digest.len() - 1] & 0x0f);
    let binary = u32::from_be_bytes([
        digest[at] & 0x7f,
        digest[at + 1],
        digest[at + 2],
        digest[at + 3],
    ]);
    format!("{:06}", binary % 1_000_000)
}

struct Account {
    token: String,
    scope: Scope,
    key: String,
    used: i64,
}

impl Account {
    async fn enroll(db: &mut Db, app: &bilibi_web::App, email: &str) -> Result<Self> {
        let login = app
            .user
            .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        let scope = app.security.guard(db, &login.token).await?;
        let enrollment = app
            .user
            .begin_two_factor(db, &scope, bilibi_walkthrough_fixture::PASSWORD)
            .await
            .map_err(|error| format!("begin 2FA: {error:?}"))?;
        app.user
            .confirm_two_factor(db, &scope, &code(&enrollment.key))
            .await
            .map_err(|error| format!("confirm 2FA: {error:?}"))?;
        Ok(Self {
            token: login.token,
            scope,
            key: enrollment.key,
            used: now_step(),
        })
    }

    async fn proof(&mut self) -> String {
        while now_step() <= self.used {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        self.used = now_step();
        code(&self.key)
    }
}

struct Agent<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}

struct AgentRequest<'a> {
    access: &'a AgentAccess,
    claims: &'a AgentClaims,
    trace: String,
    proof: Option<String>,
}

impl AgentRequest<'_> {
    async fn scope(&self, db: &mut Db) -> Result<Scope> {
        let scope = self.access.seal(db, self.claims, &self.trace, None).await?;
        Ok(match &self.proof {
            Some(proof) => scope.presenting_step_up(proof),
            None => scope,
        })
    }
}

impl PlanAuthority for AgentRequest<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, self.claims, true, &self.trace, None)
                .await
                .map_err(|error| match error {
                    OAuthError::Other(error) => error,
                    _ => Error::Unauthorized,
                })?;
            let scope = match &self.proof {
                Some(proof) => scope.presenting_step_up(proof),
                None => scope,
            };
            Ok(PlanIdentity {
                scope,
                credential_binding: format!("agent-connection:{}", self.claims.connection),
            })
        })
    }
}

impl<'a> Agent<'a> {
    async fn connect(
        access: &'a AgentAccess,
        db: &mut Db,
        browser: &Scope,
        name: &str,
    ) -> Result<Self> {
        let device = access.start_device(db, CLIENT_ID, name).await?;
        access
            .decide(db, browser, &device.user_code, Decision::Approve)
            .await?;
        tokio::time::sleep(Duration::from_secs(device.interval.try_into()?)).await;
        let tokens = access.exchange(db, CLIENT_ID, &device.device_code).await?;
        Ok(Self {
            access,
            claims: access.authenticate(db, &tokens.access_token, None).await?,
        })
    }

    async fn commit(
        &self,
        db: &mut Db,
        plans: &Plans,
        key: &str,
        input: Value,
        proof: Option<String>,
    ) -> Result<Value> {
        let operations = [PlannedOperation {
            key: key.into(),
            input,
        }];
        let preview_request = AgentRequest {
            access: self.access,
            claims: &self.claims,
            trace: uuid::Uuid::new_v4().to_string(),
            proof: None,
        };
        let preview = plans.preview(db, &preview_request, &operations).await?;
        ensure(
            preview["valid"] == true,
            &format!("{key} has a valid AI review"),
        )?;
        let request = AgentRequest {
            access: self.access,
            claims: &self.claims,
            trace: uuid::Uuid::new_v4().to_string(),
            proof,
        };
        let scope = request.scope(db).await?;
        Ok(plans.commit(db, &scope, &request, &operations).await?)
    }
}

async fn page_submit(
    db: &mut Db,
    contracts: &PageContracts,
    account: &Account,
    scope: &Scope,
    service: &'static str,
    event: &'static str,
    contract: &'static str,
    input: Value,
) -> Result<Value> {
    Ok(contracts
        .submit(
            db,
            &Call {
                scope,
                credential: &account.token,
                service,
                event,
                contract,
            },
            input,
        )
        .await?)
}

async fn action_count(client: &tokio_postgres::Client, key: &str) -> Result<i64> {
    Ok(client
        .query_one(
            "SELECT count(*) FROM base_audit_actions WHERE tenant_id=1 AND event=$1",
            &[&key],
        )
        .await?
        .get(0))
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_USER_SETTINGS_PARITY").as_deref() != Ok("disposable") {
        return Err("set BILIBI_USER_SETTINGS_PARITY=disposable".into());
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35588")?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let contracts = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let mut owner = Account::enroll(db, &app, "manager@example.test").await?;
    let mut administrator = Account::enroll(db, &app, "admin@example.test").await?;
    let mut next = Account::enroll(db, &app, "contractor@example.test").await?;
    let owner_agent =
        Agent::connect(&access, db, &owner.scope, "User settings parity owner").await?;
    let administrator_agent = Agent::connect(
        &access,
        db,
        &administrator.scope,
        "User settings parity administrator",
    )
    .await?;
    let next_agent =
        Agent::connect(&access, db, &next.scope, "User settings parity recipient").await?;
    db.get()
        .await?
        .execute(
            "UPDATE user_identities SET email_verified_at=now() WHERE id=2",
            &[],
        )
        .await?;

    let profile = contracts
        .read(db, &owner.scope, "core.user.profile.read", &json!({}))
        .await?;
    page_submit(
        db,
        &contracts,
        &owner,
        &owner.scope,
        "core/user.profile",
        "save_profile",
        "core.user.profile.update",
        json!({"version":profile["result"]["version"],"name":"Browser Profile","email":profile["result"]["email"]}),
    )
    .await?;
    let profile = contracts
        .read(db, &owner.scope, "core.user.profile.read", &json!({}))
        .await?;
    owner_agent
        .commit(
            db,
            &plans,
            "core.user.profile.update",
            json!({"version":profile["result"]["version"],"name":"Agent Profile","email":profile["result"]["email"]}),
            None,
        )
        .await?;
    let profile = contracts
        .read(db, &owner.scope, "core.user.profile.read", &json!({}))
        .await?;
    let refused = plans
        .preview(
            db,
            &AgentRequest { access: &access, claims: &owner_agent.claims, trace: uuid::Uuid::new_v4().to_string(), proof: None },
            &[PlannedOperation { key: "core.user.profile.update".into(), input: json!({"version":profile["result"]["version"],"name":"Agent Profile","email":"agent-cannot-own@example.test"}) }],
        )
        .await?;
    ensure(
        refused["valid"] == false,
        "AI Connect cannot replace the portable email without browser credential ownership",
    )?;

    for by_agent in [false, true] {
        if by_agent {
            owner_agent
                .commit(
                    db,
                    &plans,
                    "core.user.recovery.send",
                    json!({"user_id":2}),
                    None,
                )
                .await?;
        } else {
            page_submit(
                db,
                &contracts,
                &owner,
                &owner.scope,
                "core/user.pages",
                "send_recovery",
                "core.user.recovery.send",
                json!({"user_id":2}),
            )
            .await?;
        }
    }

    let client = db.get().await?;
    let update =
        bilibi_authz::decide(&**client, &administrator.scope, bilibi_authz::roles::UPDATE).await?;
    let granted = bilibi_authz::decide(&**client, &administrator.scope, "admin.user.view").await?;
    ensure(
        update.allowed && granted.allowed,
        "the fixture administrator may administer and already holds the direct capability",
    )?;
    let grants = app
        .services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?;
    grants
        .verify_principal(&**client, &administrator.scope, 7)
        .await
        .map_err(|error| format!("direct-capability target proof failed: {error:?}"))?;
    grants
        .validate_direct(
            &**client,
            &administrator.scope,
            7,
            "admin.user.view",
            Some(bilibi_authz::grants::Direct::Allow(
                bilibi_authz::Reach::All,
            )),
        )
        .await
        .map_err(|error| format!("direct-capability escalation proof failed: {error:?}"))?;
    db.release();
    let capability_scope = administrator
        .scope
        .clone()
        .presenting_step_up(&administrator.proof().await);
    page_submit(
        db,
        &contracts,
        &administrator,
        &capability_scope,
        "core/user.pages",
        "add_selected_capabilities",
        "base.authz_agent.principal_capability.set",
        json!({"user_id":7,"capability":"admin.user.view","rule":"allow"}),
    )
    .await?;
    println!("PASS browser direct-capability contract committed");
    administrator_agent
        .commit(
            db,
            &plans,
            "base.authz_agent.principal_capability.set",
            json!({"user_id":7,"capability":"admin.user.view","rule":"clear"}),
            Some(administrator.proof().await),
        )
        .await?;

    let boundary = app
        .services
        .get::<NotificationBoundary>("base/notifications.sink")?;
    let client = db.get_mut().await?;
    let mut tx = app
        .user
        .mutations
        .begin(
            &mut *client,
            owner.scope.mutation_context("walkthrough.notifications"),
        )
        .await?;
    boundary
        .notify(
            &mut tx,
            &owner.scope,
            &[owner.scope.user()],
            &Notice::new("Browser notice"),
        )
        .await?;
    boundary
        .notify(
            &mut tx,
            &owner.scope,
            &[owner.scope.user()],
            &Notice::new("Agent notice"),
        )
        .await?;
    tx.commit().await?;
    db.release();
    let listed = contracts
        .read(db, &owner.scope, "core.user.notification.list", &json!({}))
        .await?;
    let ids: Vec<i64> = listed["result"]["notifications"]
        .as_array()
        .ok_or("notifications")?
        .iter()
        .take(2)
        .filter_map(|item| item["id"].as_i64())
        .collect();
    ensure(ids.len() == 2, "two own notifications are available")?;
    page_submit(
        db,
        &contracts,
        &owner,
        &owner.scope,
        "core/user.pages",
        "mark_read",
        "core.user.notification.mark_read",
        json!({"notification_id":ids[0]}),
    )
    .await?;
    owner_agent
        .commit(
            db,
            &plans,
            "core.user.notification.mark_read",
            json!({"notification_id":ids[1]}),
            None,
        )
        .await?;

    let client = db.get().await?;
    client.execute("INSERT INTO user_bootstrap(id,tenant_name,company_name,company_code,admin_email,tenant_id,user_id,company_id,affiliation_settled_at) SELECT 1,t.name,c.name,c.code,i.email,t.id,u.id,c.id,now() FROM tenants t JOIN platform_operator o ON o.tenant_id=t.id AND o.singleton JOIN tenant_primary_companies pc ON pc.tenant_id=t.id JOIN companies c ON c.tenant_id=t.id AND c.id=pc.company_id JOIN users u ON u.tenant_id=t.id AND u.id=1 JOIN user_identities i ON i.id=u.identity_id ON CONFLICT(id) DO NOTHING", &[]).await?;
    db.release();
    let owner_scope = owner.scope.clone().presenting_step_up(&owner.proof().await);
    let offer = page_submit(
        db,
        &contracts,
        &owner,
        &owner_scope,
        "core/user.pages",
        "confirm_offer_ownership",
        "core.user.ownership_transfer.start",
        json!({"user_id":7}),
    )
    .await?;
    let offer_id = offer["result"]["offer_id"].as_i64().ok_or("offer id")?;
    next_agent
        .commit(
            db,
            &plans,
            "core.user.ownership_transfer.accept",
            json!({"offer_id":offer_id}),
            Some(next.proof().await),
        )
        .await?;

    let denied = owner_agent
        .commit(
            db,
            &plans,
            "core.user.ownership_transfer.start",
            json!({"user_id":5}),
            Some(owner.proof().await),
        )
        .await;
    ensure(denied.is_err(), "the former owner is refused live")?;

    let client = bilibi_walkthrough_fixture::checking().await?;
    for (key, minimum) in [
        ("core.user.profile.update", 2),
        ("core.user.recovery.send", 2),
        ("base.authz_agent.principal_capability.set", 2),
        ("core.user.notification.mark_read", 2),
        ("core.user.ownership_transfer.start", 1),
        ("core.user.ownership_transfer.accept", 1),
    ] {
        ensure(
            action_count(&client, key).await? >= minimum,
            &format!("browser and AI history use {key}"),
        )?;
    }
    println!("PASS user settings browser and AI Connect parity");
    Ok(())
}
