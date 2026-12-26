//! Browser and AI Connect parity for profile, recovery, direct grants,
//! ownership transfer and notification read state.
//! Run only against a disposable database.
use bilibi_agent_api::{
    page::{Call, PageContracts},
    plans::{CommitReview, PlanAuthority, PlanIdentity, PlannedOperation, Plans},
};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::{Db, Error};
use bilibi_notifications::{Notice, NotificationBoundary};
use bilibi_tenancy::{ProofFuture, Scope};
use bilibi_ui::page::{LiveInput, LiveRequest, PageRequest, PageService};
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

    fn request(&self, proof: Option<String>) -> AgentRequest<'_> {
        AgentRequest {
            access: self.access,
            claims: &self.claims,
            trace: uuid::Uuid::new_v4().to_string(),
            proof,
        }
    }

    async fn confirm_and_commit(
        &self,
        db: &mut Db,
        plans: &Plans,
        users: &bilibi_user::UserService,
        browser: &mut Account,
        operation: PlannedOperation,
    ) -> Result<Value> {
        let request = self.request(None);
        let scope = request.scope(db).await?;
        let target = operation.input["user_id"]
            .as_i64()
            .or_else(|| operation.input["offer_id"].as_i64())
            .ok_or("ownership confirmation target")?;
        let operations = [operation];
        let Err(bilibi_agent_api::Error::Backend(Error::StepUpRequired { operation, reason })) =
            plans.commit(db, &scope, &request, &operations).await
        else {
            return Err("ownership must require fresh 2FA on the AI connection".into());
        };
        ensure(
            operation == operations[0].key,
            "the refusal names the ownership operation",
        )?;
        let confirmation = self
            .access
            .create_step_up_confirmation(db, &scope, operation, reason, &operations)
            .await?;
        let confirmation = if operations[0].input["user_id"].is_i64() {
            let checker = bilibi_walkthrough_fixture::checking().await?;
            let success_sql = "SELECT count(*) FROM base_audit_actions WHERE tenant_id=1 AND event IN ('step_up.passed','step_up.window_opened') AND payload->>'operation'=$1";
            let refused_sql = "SELECT count(*) FROM base_audit_actions WHERE tenant_id=1 AND event='step_up.refused' AND payload->>'operation'=$1";
            let success_before: i64 = checker
                .query_one(success_sql, &[&operations[0].key])
                .await?
                .get(0);
            let refused_before: i64 = checker
                .query_one(refused_sql, &[&operations[0].key])
                .await?
                .get(0);
            checker.batch_execute(
                "CREATE FUNCTION walkthrough_refuse_confirmation() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN RAISE EXCEPTION 'fixture refuses confirmation audit'; END $$;
                 CREATE TRIGGER walkthrough_refuse_confirmation BEFORE INSERT ON base_audit_actions
                 FOR EACH ROW WHEN (NEW.event='agent_access.confirmation.confirm')
                 EXECUTE FUNCTION walkthrough_refuse_confirmation()",
            ).await?;
            let code = browser.proof().await;
            let refused = self
                .access
                .submit_confirmation(db, &browser.scope, &confirmation.id, &code)
                .await;
            checker
                .batch_execute(
                    "DROP TRIGGER walkthrough_refuse_confirmation ON base_audit_actions;
                 DROP FUNCTION walkthrough_refuse_confirmation()",
                )
                .await?;
            ensure(
                matches!(
                    refused,
                    Err(OAuthError::Other(ref error))
                        if error.sqlstate()
                            == Some(&tokio_postgres::error::SqlState::RAISE_EXCEPTION)
                ),
                "a valid-code confirmation reaches and rolls back on the injected audit refusal",
            )?;
            let success_after: i64 = checker
                .query_one(success_sql, &[&operations[0].key])
                .await?
                .get(0);
            ensure(
                success_after == success_before,
                "a rolled-back confirmation rolls back its step-up success audit row too",
            )?;
            let cancelled = self
                .access
                .cancel_confirmation(db, &browser.scope, &confirmation.id)
                .await?;
            ensure(
                cancelled.status == "cancelled",
                "the rolled-back confirmation can still be cancelled",
            )?;
            ensure(
                matches!(
                    plans.commit(db, &scope, &request, &operations).await,
                    Err(bilibi_agent_api::Error::Backend(
                        Error::StepUpRequired { .. }
                    ))
                ),
                "a rolled-back confirmation leaves no usable ownership proof",
            )?;
            let refused_after: i64 = checker
                .query_one(refused_sql, &[&operations[0].key])
                .await?
                .get(0);
            ensure(
                refused_after > refused_before,
                "independent step-up refusal evidence still records on retry",
            )?;
            self.access
                .create_step_up_confirmation(db, &scope, operation, reason, &operations)
                .await?
        } else {
            confirmation
        };
        let code = browser.proof().await;
        let confirmed = self
            .access
            .submit_confirmation(db, &browser.scope, &confirmation.id, &code)
            .await?;
        ensure(
            confirmed.status == "confirmed" && confirmed.target_id == Some(target),
            "the holder confirmed in Bilibi",
        )?;
        let retry = self.request(None);
        let scope = retry.scope(db).await?;
        let changed_target = if operations[0].input["user_id"].is_i64() {
            users.offer_ownership(db, &scope, 4).await.map(|_| ())
        } else {
            users.accept_ownership(db, &scope, target + 1).await
        };
        ensure(
            matches!(
                changed_target,
                Err(bilibi_user::OwnershipError::Access(
                    Error::StepUpRequired { .. }
                ))
            ),
            "the confirmation cannot authorize another account or offer",
        )?;
        Ok(plans.commit(db, &scope, &retry, &operations).await?)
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
        let preview = plans.preview(db, &self.request(None), &operations).await?;
        ensure(
            preview["valid"] == true,
            &format!("{key} has a valid AI review"),
        )?;
        let request = self.request(proof);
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

fn find_notice(reply: &Value, id: i64) -> Result<&Value> {
    reply["result"]["notifications"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["id"] == id))
        .ok_or_else(|| format!("missing notification {id}").into())
}

async fn recovery_mail(
    mailbox: &bilibi_mail::Mailbox,
    before: usize,
) -> Result<bilibi_mail::Parsed> {
    for _ in 0..50 {
        let entries = mailbox.entries()?;
        if entries.len() > before {
            let wire = mailbox.read(&entries[0].id)?;
            return Ok(bilibi_mail::parse(
                wire.as_bytes(),
                &bilibi_mail::ParseLimits::default(),
            )?);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err("recovery email did not arrive".into())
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

const ALERT_ME: &str = "core.user.notification.alert_me";
const ALERT_COLLEAGUE: &str = "core.user.notification.alert_colleague";
const COLLEAGUES: &str = "core.user.notification.colleague.list";

/// Alerts an AI connection sends: to its person, to a colleague, and what
/// stops one. The staff colleague holds the permission through the Staff role.
async fn alerts(
    db: &mut Db,
    app: &bilibi_web::App,
    contracts: &PageContracts,
    plans: &Plans,
    administrator: &Scope,
    owner: &Agent<'_>,
    colleague: &Account,
    colleague_agent: &Agent<'_>,
) -> Result<()> {
    owner
        .commit(
            db,
            plans,
            "core.user.notification.channel.set",
            json!({"channel":"email","on":true}),
            None,
        )
        .await?;
    let scope = owner.request(None).scope(db).await?;
    let own_page = format!("/users/{}", scope.user());
    let sent = owner
        .commit(
            db,
            plans,
            ALERT_ME,
            json!({"title":"Stock of blue paint is low","details":"3 tins left","path":own_page}),
            None,
        )
        .await?;
    println!("alerted: {}", sent["results"][0]);
    let listed = contracts
        .read(db, &scope, "core.user.notification.list", &json!({}))
        .await?;
    let newest = &listed["result"]["notifications"][0];
    println!("listed: {newest}");
    ensure(
        newest["title"] == "Stock of blue paint is low"
            && newest["path"] == own_page.as_str()
            && newest["read"] == false
            && newest["kind"] == "core.user.alert",
        "an alert to its own person arrives in that person's notifications",
    )?;

    let checker = bilibi_walkthrough_fixture::checking().await?;
    let queued: i64 = checker
        .query_one(
            "SELECT count(*) FROM base_queue_jobs WHERE worker_id='core/user-notification-delivery' AND args->>'channel'='email' AND (args->>'notification_id')::bigint=$1",
            &[&newest["id"].as_i64()],
        )
        .await?
        .get(0);
    ensure(
        queued == 1,
        "and goes to the email channel that person turned on",
    )?;

    // A colleague, found by name by someone in the Staff role, not before.
    let without = colleague_agent.request(None).scope(db).await?;
    ensure(
        contracts
            .read(db, &without, COLLEAGUES, &json!({}))
            .await
            .is_err(),
        "without the permission a colleague cannot be looked up",
    )?;
    checker
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id) SELECT 1,$1,id FROM roles WHERE tenant_id=1 AND is_system AND code='staff'",
            &[&colleague.scope.user()],
        )
        .await?;
    let staff = colleague_agent.request(None).scope(db).await?;
    let found = contracts
        .read(db, &staff, COLLEAGUES, &json!({"name":"profile"}))
        .await?;
    println!("found: {}", found["result"]);
    ensure(
        found["result"]["colleagues"][0]["user_id"] == scope.user(),
        "staff find a colleague by the start of a name",
    )?;
    ensure(
        !found.to_string().contains('@'),
        "the colleague search shows no address",
    )?;
    colleague_agent
        .commit(
            db,
            plans,
            ALERT_COLLEAGUE,
            json!({"user_id":scope.user(),"title":"The visitor is here","path":own_page}),
            None,
        )
        .await?;
    let listed = contracts
        .read(db, &scope, "core.user.notification.list", &json!({}))
        .await?;
    let title = listed["result"]["notifications"][0]["title"].clone();
    println!("from a colleague: {title}");
    ensure(
        title == "Kim Contractor: The visitor is here",
        "an alert to a colleague starts with the sender's name",
    )?;
    let audited: i64 = checker
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='notification' AND new_values->>'title'='Kim Contractor: The visitor is here'",
            &[],
        )
        .await?
        .get(0);
    ensure(audited == 1, "the alert is in the audit history once")?;

    // At Ask before saving, an alert to the connection's own person needs no
    // approval; one to a colleague, or beside another write, still does.
    colleague_agent
        .commit(
            db,
            plans,
            "core.agent.permission.set",
            json!({"level":"review"}),
            None,
        )
        .await?;
    let alert = |key: &str, input: Value| PlannedOperation {
        key: key.into(),
        input,
    };
    let own = || alert(ALERT_ME, json!({"title":"While you were away"}));
    let to_colleague = || {
        alert(
            ALERT_COLLEAGUE,
            json!({"user_id":scope.user(),"title":"Please look"}),
        )
    };
    for (operations, needs_approval, what) in [
        (vec![own()], false, "an alert to its own person"),
        (vec![to_colleague()], true, "an alert to a colleague"),
        (
            vec![
                own(),
                alert("core.user.notification.mark_all_read", json!({})),
            ],
            true,
            "a plan that also holds another write",
        ),
    ] {
        let request = colleague_agent.request(None);
        let preview = plans.preview(db, &request, &operations).await?;
        ensure(
            preview["permission"] == "review"
                && preview.get("without_approval").is_none() == needs_approval,
            &format!("the review says whether {what} needs approval"),
        )?;
        let committing = request.scope(db).await?;
        let unapproved = plans
            .commit_with_review(
                db,
                &committing,
                &request,
                &operations,
                CommitReview::WithoutReview,
            )
            .await;
        if needs_approval {
            ensure(
                matches!(
                    unapproved,
                    Err(bilibi_agent_api::Error::ReviewRequired { .. })
                ),
                &format!("{what} is refused until approved"),
            )?;
            plans.commit(db, &committing, &request, &operations).await?;
            println!("PASS {what} is sent once approved");
        } else {
            unapproved?;
            println!("PASS {what} is sent without approval");
        }
    }

    let recorded: Vec<Option<String>> = checker
        .query(
            "SELECT agent_permission FROM base_audit_mutations WHERE tenant_id=1 AND auditable_type='notification' AND new_values->>'title' IN ('While you were away','Kim Contractor: Please look') ORDER BY id",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    ensure(
        recorded == [Some("review".to_owned()), None, None],
        "Audit marks only the alert sent without approval, with the level it was sent at",
    )?;

    // What is refused, before anything is sent.
    for (agent, key, input, field) in [
        (owner, ALERT_ME, json!({"title":"Two\nlines"}), "title"),
        (
            owner,
            ALERT_ME,
            json!({"title":"Look","path":"//elsewhere.test"}),
            "path",
        ),
        (
            colleague_agent,
            ALERT_COLLEAGUE,
            json!({"user_id":987_654,"title":"Look"}),
            "user_id",
        ),
    ] {
        let preview = plans
            .preview(
                db,
                &agent.request(None),
                &[PlannedOperation {
                    key: key.into(),
                    input,
                }],
            )
            .await?;
        println!("refused {field}: {}", preview["results"][0]);
        ensure(
            preview["valid"] == false && preview["results"][0].to_string().contains(field),
            &format!("a wrong {field} is refused in the review"),
        )?;
    }

    let grants = app
        .services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?;
    grants
        .set_direct(
            db,
            administrator,
            colleague.scope.user(),
            "core.user.notification.send",
            Some(bilibi_authz::grants::Direct::Deny),
        )
        .await?;
    let staff = colleague_agent.request(None).scope(db).await?;
    ensure(
        contracts
            .read(db, &staff, COLLEAGUES, &json!({}))
            .await
            .is_err(),
        "someone denied the permission cannot search colleagues",
    )?;
    let denied = colleague_agent
        .commit(
            db,
            plans,
            ALERT_COLLEAGUE,
            json!({"user_id":scope.user(),"title":"Again"}),
            None,
        )
        .await;
    ensure(denied.is_err(), "nor alert one")?;
    colleague_agent
        .commit(db, plans, ALERT_ME, json!({"title":"Still mine"}), None)
        .await?;

    // The hourly limit, one alert short of it.
    checker
        .execute(
            "INSERT INTO notifications(tenant_id,user_id,type,title,sent_by) SELECT 1,$1,'core.user.alert','Earlier',$1 FROM generate_series(1,59-(SELECT count(*)::int FROM notifications WHERE tenant_id=1 AND sent_by=$1))",
            &[&colleague.scope.user()],
        )
        .await?;
    let last = || PlannedOperation {
        key: ALERT_ME.into(),
        input: json!({"title":"The last one"}),
    };
    let preview = plans
        .preview(db, &colleague_agent.request(None), &[last(), last()])
        .await?;
    ensure(
        preview["results"][0]["valid"] == true && preview["results"][1]["valid"] == false,
        "a plan's own earlier alerts count against the limit in its review",
    )?;
    colleague_agent
        .commit(db, plans, ALERT_ME, json!({"title":"The last one"}), None)
        .await?;
    let request = colleague_agent.request(None);
    let operations = [PlannedOperation {
        key: ALERT_ME.into(),
        input: json!({"title":"One too many"}),
    }];
    let preview = plans.preview(db, &request, &operations).await?;
    println!("at the limit: {}", preview["results"][0]);
    ensure(
        preview["valid"] == false && preview.to_string().contains("60 alerts in the last hour"),
        "the hourly limit refuses the next alert and says when it can go",
    )?;
    let committing = request.scope(db).await?;
    ensure(
        plans
            .commit(db, &committing, &request, &operations)
            .await
            .is_err(),
        "the write itself keeps the limit too",
    )?;
    Ok(())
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
    let page = app
        .services
        .get::<PageService<Scope, Error>>("core/user.profile")?;
    let mut live = page
        .0
        .mount(PageRequest {
            db,
            operation: "profile",
            scope: Some(&owner.scope),
            path: &Default::default(),
            query: &Default::default(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("mounted profile page")?;
    let form = live
        .update(LiveRequest {
            db,
            scope: &owner.scope,
            credential: &owner.token,
            input: LiveInput::Refresh,
        })
        .await?;
    let hidden = |name: &str| {
        form.html
            .split_once(&format!("name=\"profile[{name}]\" value=\""))
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(value, _)| value)
            .ok_or("version in rendered profile form")
    };
    let mut stale = json!({
        "type":"save_profile",
        "profile[name]":"Stale Profile",
        "profile[email]":"manager@example.test",
        "profile[landing_menu_id]":"",
        "profile[version]":hidden("version")?,
        "profile[landing_version]":hidden("landing_version")?,
    });
    db.get().await?.execute(
        "UPDATE user_identities SET email=$1 WHERE id=(SELECT identity_id FROM users WHERE tenant_id=1 AND id=1)",
        &[&"manager@intranet"],
    ).await?;
    for event in ["save_profile", "validate", "save_profile"] {
        stale["type"] = json!(event);
        live.update(LiveRequest {
            db,
            scope: &owner.scope,
            credential: &owner.token,
            input: LiveInput::Event(&stale),
        })
        .await?;
    }

    let profile = contracts
        .read(db, &owner.scope, "core.user.profile.read", &json!({}))
        .await?;
    ensure(
        profile["result"]["email"] == "manager@intranet"
            && profile["result"]["name"] == "Browser Profile",
        "the stale save left the shared email and membership name intact",
    )?;
    let landing = contracts
        .read(db, &owner.scope, "core.user.landing.read", &json!({}))
        .await?;
    let menu_id = landing["result"]["pages"]
        .as_array()
        .and_then(|pages| {
            pages
                .iter()
                .find(|page| page["id"] != landing["result"]["menu_id"])
        })
        .and_then(|page| page["id"].as_str())
        .ok_or("a reachable landing page in the fixture")?;
    let operations = [
        PlannedOperation {
            key: "core.user.profile.update".into(),
            input: json!({"version":profile["result"]["version"],"name":format!("{}Agent Profile", " ".repeat(255)),"email":" manager@intranet "}),
        },
        PlannedOperation {
            key: "core.user.landing.set".into(),
            input: json!({"version":landing["result"]["version"],"menu_id":menu_id}),
        },
    ];
    let request = owner_agent.request(None);
    let preview = plans.preview(db, &request, &operations).await?;
    ensure(
        preview["valid"] == true,
        "the mixed plan accepts the normalized name and local sign-in address",
    )?;
    let scope = request.scope(db).await?;
    let history = bilibi_walkthrough_fixture::checking().await?;
    let profile_actions = action_count(&history, "core.user.profile.update").await?;
    let other_actions = action_count(&history, "base.agent_api.write").await?;
    let saved = plans.commit(db, &scope, &request, &operations).await?;
    ensure(
        saved["results"][0]["result"]["result"]["name"] == "Agent Profile"
            && saved["results"][1]["result"]["result"]["after"] == menu_id,
        "the mixed plan saved the normalized name and landing choice",
    )?;
    ensure(
        action_count(&history, "core.user.profile.update").await? == profile_actions + 1
            && action_count(&history, "base.agent_api.write").await? == other_actions + 1,
        "the mixed plan records the profile event and one plan event",
    )?;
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

    let mixed_recovery = plans
        .preview(
            db,
            &owner_agent.request(None),
            &[
                PlannedOperation {
                    key: "core.user.recovery.send".into(),
                    input: json!({"user_id": 2}),
                },
                PlannedOperation {
                    key: "core.user.profile.update".into(),
                    input: json!({"version": profile["result"]["version"], "name": "Agent Profile", "email": "manager@intranet"}),
                },
            ],
        )
        .await;
    ensure(
        matches!(
            mixed_recovery,
            Err(bilibi_agent_api::Error::InvalidInput(_))
        ),
        "mixed recovery and profile plans are refused as non-homogeneous",
    )?;
    let mailbox = bilibi_mail::Mailbox::new(std::env::var("BILIBI_MAIL_DIR")?.into(), 100);
    let mut original_link = None;
    for by_agent in [false, true] {
        let before = mailbox.entries()?.len();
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
        let mail = recovery_mail(&mailbox, before).await?;
        ensure(
            mail.to.len() == 1
                && mail.to[0].email == "viewer@example.test"
                && mail.subject.as_deref() == Some("Recover your sign-in"),
            "recovery mail is delivered to the verified fixture recipient",
        )?;
        let token = mail
            .text
            .as_deref()
            .unwrap_or_default()
            .lines()
            .find_map(|line| line.split_once("/reset-password/").map(|(_, link)| link))
            .and_then(|link| link.split_once('?').map(|(token, _)| token));
        if by_agent {
            ensure(
                token.is_none(),
                "a repeat recovery respects the reset-link throttle",
            )?;
        } else {
            original_link = Some(
                token
                    .ok_or("a reset link in the recovery message")?
                    .to_owned(),
            );
        }
        ensure(
            app.user
                .reset_link_valid(
                    db,
                    "viewer@example.test",
                    original_link.as_deref().ok_or("original reset link")?,
                )
                .await?,
            "the issued reset link remains valid for the verified recipient",
        )?;
    }

    let viewer_login = app
        .user
        .login(
            db,
            "viewer@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let viewer_scope = app.security.guard(db, &viewer_login.token).await?;
    let viewer_profile = contracts
        .read(db, &viewer_scope, "core.user.profile.read", &json!({}))
        .await?;
    let token = original_link.as_deref().ok_or("original reset link")?;
    let mut reset_db = pool.open();
    let reset_user = app.user.clone();
    let reset_token = token.to_owned();
    let reset_task = tokio::spawn(async move {
        reset_user
            .reset_password(
                &mut reset_db,
                "viewer@example.test",
                &reset_token,
                "Recovery: new password 28!",
            )
            .await
    });
    let write_result = contracts
        .submit(
            db,
            &Call {
                scope: &viewer_scope,
                credential: &viewer_login.token,
                service: "core/user.profile",
                event: "save_profile",
                contract: "core.user.profile.update",
            },
            json!({
                "version": viewer_profile["result"]["version"],
                "name": "Concurrent Viewer",
                "email": viewer_profile["result"]["email"],
            }),
        )
        .await;
    let reset_result = reset_task.await?;
    ensure(
        matches!(
            reset_result,
            Ok(()) | Err(bilibi_user::CredentialError::Other(Error::Conflict))
        ),
        &format!(
            "concurrent password reset completes or returns a retryable conflict without deadlocking (got {reset_result:?})"
        ),
    )?;
    ensure(
        matches!(
            write_result,
            Ok(_)
                | Err(bilibi_agent_api::Error::Backend(
                    Error::Unauthorized | Error::Conflict
                ))
        ),
        &format!(
            "concurrent reviewed profile save completes or refuses cleanly without deadlocking (got {write_result:?})"
        ),
    )?;
    if reset_result.is_err() {
        app.user
            .reset_password(
                db,
                "viewer@example.test",
                token,
                "Recovery: new password 28!",
            )
            .await?;
    }
    ensure(
        !app.user
            .reset_link_valid(db, "viewer@example.test", token)
            .await?,
        "redeeming the recovery link consumes it",
    )?;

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
    let rule = "SELECT is_allowed,reach FROM principal_capabilities WHERE tenant_id=1 AND user_id=7 AND capability='admin.user.view'";
    let state = bilibi_walkthrough_fixture::checking().await?;
    let granted = state.query_one(rule, &[]).await?;
    ensure(
        granted.get::<_, bool>(0) && granted.get::<_, String>(1) == "all",
        "the browser saved the exact direct allow rule",
    )?;
    administrator_agent
        .commit(
            db,
            &plans,
            "base.authz_agent.principal_capability.set",
            json!({"user_id":7,"capability":"admin.user.view","rule":"clear"}),
            Some(administrator.proof().await),
        )
        .await?;
    ensure(
        state.query_opt(rule, &[]).await?.is_none(),
        "AI Connect cleared that direct rule",
    )?;

    let record_page = format!("/users/{}", owner.scope.user());
    let boundary = app
        .services
        .get::<NotificationBoundary>("base/notifications.sink")?;
    let portal_failure = "Invitation to invitee@example.test was not delivered";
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
            &Notice::new(portal_failure)
                .kind("portal.invitation_failed")
                .body("Check invitee@example.test and invite again.")
                .url("/settings/profile"),
        )
        .await?;
    boundary
        .notify(
            &mut tx,
            &owner.scope,
            &[owner.scope.user()],
            &Notice::new("Agent notice")
                .body("Browser-only text")
                .url(&record_page),
        )
        .await?;
    tx.commit().await?;
    db.release();
    let agent_scope = owner_agent.request(None).scope(db).await?;
    let listed = contracts
        .read(db, &agent_scope, "core.user.notification.list", &json!({}))
        .await?;
    let mut ids = Vec::new();
    for (title, kind) in [
        (portal_failure, "portal.invitation_failed"),
        ("Agent notice", "generic"),
    ] {
        let id: i64 = state
            .query_one(
                "SELECT id FROM notifications WHERE tenant_id=$1 AND user_id=$2 AND title=$3",
                &[&owner.scope.tenant(), &owner.scope.user(), &title],
            )
            .await?
            .get(0);
        let item = find_notice(&listed, id)?;
        ensure(
            item["read"] == false
                && item["kind"] == kind
                && item["created_at"]
                    .as_str()
                    .is_some_and(|at| at.ends_with('Z'))
                && item.get("body").is_none(),
            "an AI connection lists each notice without its message",
        )?;
        ids.push(id);
    }
    let unnamed = find_notice(&listed, ids[0])?;
    ensure(
        unnamed.get("title").is_none() && unnamed.get("path").is_none(),
        "a notice about no record gives no title or page",
    )?;
    let named = find_notice(&listed, ids[1])?;
    ensure(
        named["title"] == "Agent notice" && named["path"] == record_page.as_str(),
        "a notice about a record the connection may open gives its title and page",
    )?;
    let visit = page_submit(
        db,
        &contracts,
        &owner,
        &owner.scope,
        "core/user.pages",
        "visit",
        "core.user.notification.mark_read",
        json!({"notification_id":ids[0]}),
    )
    .await?;
    ensure(
        visit["result"]["url"] == "/settings/profile",
        "browser Visit keeps the notice destination",
    )?;
    let marked = owner_agent
        .commit(
            db,
            &plans,
            "core.user.notification.mark_read",
            json!({"notification_id":ids[1]}),
            None,
        )
        .await?;
    ensure(
        marked["results"][0]["result"]["result"]
            .get("url")
            .is_none(),
        "AI marking a notice never returns its destination",
    )?;
    let refreshed = contracts
        .read(db, &agent_scope, "core.user.notification.list", &json!({}))
        .await?;
    for id in &ids {
        let item = find_notice(&refreshed, *id)?;
        ensure(item["read"] == true, "each named notice was marked read")?;
    }
    let mixed_notifications = [
        PlannedOperation {
            key: "core.user.notification.mark_read".into(),
            input: json!({"notification_id": ids[0]}),
        },
        PlannedOperation {
            key: "core.user.notification.mark_all_read".into(),
            input: json!({}),
        },
    ];
    let mixed_preview = plans
        .preview(db, &owner_agent.request(None), &mixed_notifications)
        .await?;
    ensure(
        mixed_preview["valid"] == true,
        "mixed mark-one and mark-all notification plans preview cleanly",
    )?;
    let mixed_request = owner_agent.request(None);
    let mixed_scope = mixed_request.scope(db).await?;
    plans
        .commit(db, &mixed_scope, &mixed_request, &mixed_notifications)
        .await?;
    alerts(
        db,
        &app,
        &contracts,
        &plans,
        &administrator.scope,
        &owner_agent,
        &next,
        &next_agent,
    )
    .await?;

    let client = db.get().await?;
    client.execute("INSERT INTO user_bootstrap(id,tenant_name,company_name,company_code,admin_email,tenant_id,user_id,company_id,affiliation_settled_at) SELECT 1,t.name,c.name,c.code,i.email,t.id,u.id,c.id,now() FROM tenants t JOIN platform_operator o ON o.tenant_id=t.id AND o.singleton JOIN tenant_primary_companies pc ON pc.tenant_id=t.id JOIN companies c ON c.tenant_id=t.id AND c.id=pc.company_id JOIN users u ON u.tenant_id=t.id AND u.id=1 JOIN user_identities i ON i.id=u.identity_id ON CONFLICT(id) DO NOTHING", &[]).await?;
    db.release();
    let sessions = app
        .services
        .get::<bilibi_session::Sessions>("base/session.sessions")?;
    let client = db.get().await?;
    sessions.step_up(&**client, &owner.scope).await?;
    db.release();
    let full = owner_agent
        .request(None)
        .scope(db)
        .await?
        .with_agent_permission(bilibi_tenancy::AgentPermission::Full);
    ensure(
        matches!(
            app.user.offer_ownership(db, &full, 7).await,
            Err(bilibi_user::OwnershipError::Access(
                Error::StepUpRequired { .. }
            ))
        ),
        "Full access cannot reuse an unrelated browser check for ownership",
    )?;
    let start = PlannedOperation {
        key: "core.user.ownership_transfer.start".into(),
        input: json!({"user_id":7}),
    };
    let multi_step = plans
        .preview(
            db,
            &owner_agent.request(None),
            &[
                start.clone(),
                PlannedOperation {
                    key: "core.user.notification.mark_all_read".into(),
                    input: json!({}),
                },
            ],
        )
        .await;
    ensure(
        matches!(multi_step, Err(bilibi_agent_api::Error::InvalidInput(_))),
        "multi-step plans containing ownership transfer are refused",
    )?;
    let preview = plans
        .preview(db, &owner_agent.request(None), std::slice::from_ref(&start))
        .await?;
    let recipient = &preview["results"][0]["preview"]["result"];
    ensure(
        preview["valid"] == true
            && recipient["user_id"] == 7
            && recipient["name"] == "Kim Contractor"
            && recipient["email"] == "contractor@example.test",
        "the ownership offer names the fixture recipient and sign-in address",
    )?;
    // Confirming ownership must not open the connection's general 2FA window,
    // and switching the connection off clears any unused ownership proof.
    let reset_check_req = owner_agent.request(None);
    let reset_check_scope = reset_check_req.scope(db).await?;
    let Err(bilibi_agent_api::Error::Backend(Error::StepUpRequired {
        operation: switch_op,
        reason: switch_reason,
    })) = plans
        .commit(
            db,
            &reset_check_scope,
            &reset_check_req,
            std::slice::from_ref(&start),
        )
        .await
    else {
        return Err("ownership requires confirmation before switch-off test".into());
    };
    let switch_conf = access
        .create_step_up_confirmation(
            db,
            &reset_check_scope,
            switch_op,
            switch_reason,
            std::slice::from_ref(&start),
        )
        .await?;
    let code = owner.proof().await;
    access
        .submit_confirmation(db, &owner.scope, &switch_conf.id, &code)
        .await?;
    let checker = bilibi_walkthrough_fixture::checking().await?;
    let has_window: Option<Option<std::time::SystemTime>> = checker
        .query_opt(
            "SELECT checked_at FROM base_step_up_agent_windows WHERE tenant_id=1 AND user_id=1 AND connection_id=$1",
            &[&owner_agent.claims.connection],
        )
        .await?
        .map(|row| row.get(0));
    ensure(
        matches!(has_window, Some(None)),
        "target-bound ownership confirmation does not open a general 2FA window",
    )?;
    access
        .set_enabled(db, &owner.scope, owner_agent.claims.connection, false)
        .await?;
    access
        .set_enabled(db, &owner.scope, owner_agent.claims.connection, true)
        .await?;
    let reenabled_scope = owner_agent.request(None).scope(db).await?;
    ensure(
        matches!(
            plans
                .commit(
                    db,
                    &reenabled_scope,
                    &owner_agent.request(None),
                    std::slice::from_ref(&start),
                )
                .await,
            Err(bilibi_agent_api::Error::Backend(
                Error::StepUpRequired { .. }
            ))
        ),
        "switching the connection off invalidates an unused ownership proof",
    )?;
    let offer = owner_agent
        .confirm_and_commit(db, &plans, &app.user, &mut owner, start)
        .await?;
    let offer_id = offer["results"][0]["result"]["result"]["offer_id"]
        .as_i64()
        .ok_or("offer id")?;
    let pending_refusal = plans
        .preview(
            db,
            &owner_agent.request(None),
            &[PlannedOperation {
                key: "core.user.ownership_transfer.start".into(),
                input: json!({"user_id": 4}),
            }],
        )
        .await?;
    ensure(
        pending_refusal["valid"] == false
            && pending_refusal["results"][0]["error"]["code"] == "rejected"
            && pending_refusal["results"][0]["error"]["reason"]
                == "another ownership offer is still waiting",
        "AI preview preserves ownership refusals without aborting",
    )?;
    let accept = PlannedOperation {
        key: "core.user.ownership_transfer.accept".into(),
        input: json!({"offer_id":offer_id}),
    };
    let review = plans
        .preview(db, &next_agent.request(None), std::slice::from_ref(&accept))
        .await?;
    ensure(
        review["valid"] == true,
        "the named recipient can review the offer",
    )?;
    next_agent
        .confirm_and_commit(db, &plans, &app.user, &mut next, accept)
        .await?;

    let client = bilibi_walkthrough_fixture::checking().await?;
    let state_sql = "SELECT b.user_id,x.status,
        (SELECT count(*) FROM user_ownership_transfers WHERE tenant_id=1 AND status='pending')
        FROM user_bootstrap b JOIN user_ownership_transfers x ON x.tenant_id=b.tenant_id AND x.id=$1
        WHERE b.tenant_id=1 AND b.id=1";
    let before = client.query_one(state_sql, &[&offer_id]).await?;
    ensure(
        before.get::<_, i64>(0) == 7
            && before.get::<_, String>(1) == "accepted"
            && before.get::<_, i64>(2) == 0,
        "the transfer replaced the receipt and accepted the offer",
    )?;
    let operations = [PlannedOperation {
        key: "core.user.ownership_transfer.start".into(),
        input: json!({"user_id":4}),
    }];
    let review = plans
        .preview(db, &next_agent.request(None), &operations)
        .await?;
    ensure(
        review["valid"] == true,
        "the new owner can offer ownership to the fixture administrator",
    )?;
    let request = owner_agent.request(None);
    let scope = request.scope(db).await?;
    let denied = plans.commit(db, &scope, &request, &operations).await;
    ensure(
        matches!(denied, Err(bilibi_agent_api::Error::PlanRejected(results)) if results[0]["error"]["code"] == "missing_capability"),
        "the former owner is refused live for loss of ownership",
    )?;
    let after = client.query_one(state_sql, &[&offer_id]).await?;
    ensure(
        after.get::<_, i64>(0) == 7
            && after.get::<_, String>(1) == "accepted"
            && after.get::<_, i64>(2) == 0,
        "the refusal left the ownership receipt and offer state intact",
    )?;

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
    confirm_changed_email(db, &app).await?;
    println!("PASS user settings browser and AI Connect parity");
    Ok(())
}

/// A changed sign-in email sends a confirmation link, Profile says the new
/// address is unverified even when the typed address needs no normalisation,
/// and opening that link marks it verified. An address that was never changed
/// can send the same link from Profile.
async fn confirm_changed_email(db: &mut Db, app: &bilibi_web::App) -> Result<()> {
    // Staff still has the fixture password. The recovery proof replaced the viewer's.
    let login = app
        .user
        .login(
            db,
            "staff@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await
        .map_err(|error| format!("staff login: {error:?}"))?;
    ensure(!login.pending, "staff signs in without a second step")?;
    let scope = app.security.guard(db, &login.token).await?;
    db.get()
        .await?
        .execute(
            "UPDATE user_identities SET email_verified_at=NULL WHERE lower(email)='staff@example.test'",
            &[],
        )
        .await?;
    let page = app
        .services
        .get::<PageService<Scope, Error>>("core/user.profile")?;
    let mut live = page
        .0
        .mount(PageRequest {
            db,
            operation: "profile",
            scope: Some(&scope),
            path: &Default::default(),
            query: &Default::default(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("mounted viewer profile page")?;
    let shown = live
        .update(LiveRequest {
            db,
            scope: &scope,
            credential: &login.token,
            input: LiveInput::Refresh,
        })
        .await?;
    ensure(
        shown.html.contains("This email address is unverified.")
            && shown.html.contains("profile-send-verification"),
        "an address that was never changed offers a confirmation link",
    )?;
    ensure(
        !shown.html.contains("Your new email address is unverified."),
        "the save message is not shown before a change",
    )?;
    let mailbox = bilibi_mail::Mailbox::new(std::env::var("BILIBI_MAIL_DIR")?.into(), 200);
    let before_send = mail_count(&mailbox);
    let sent = live
        .update(LiveRequest {
            db,
            scope: &scope,
            credential: &login.token,
            input: LiveInput::Event(&json!({"type":"send_verification"})),
        })
        .await?;
    ensure(
        sent.html.contains("Confirmation link sent."),
        "Profile says the confirmation link was sent",
    )?;
    let first = wait_mail(&mailbox, before_send).await?;
    let first_url = mail_link(&first).ok_or("confirmation link in the first email")?;
    ensure(
        first_url.contains("/verify-email/")
            && first
                .to
                .first()
                .is_some_and(|to| to.email == "staff@example.test"),
        "the first link is a confirmation link for the current address",
    )?;
    let hidden = |html: &str, name: &str| -> Result<String> {
        html.split_once(&format!("name=\"profile[{name}]\" value=\""))
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(value, _)| value.to_owned())
            .ok_or_else(|| format!("{name} in the profile form").into())
    };
    let before_change = mail_count(&mailbox);
    let saved = live
        .update(LiveRequest {
            db,
            scope: &scope,
            credential: &login.token,
            input: LiveInput::Event(&json!({
                "type":"save_profile",
                "profile[name]":"Sam Staff",
                "profile[email]":"sam.staff@example.test",
                "profile[landing_menu_id]":"",
                "profile[version]":hidden(&sent.html, "version")?,
                "profile[landing_version]":hidden(&sent.html, "landing_version")?,
            })),
        })
        .await?;
    if !saved.html.contains("Your new email address is unverified.") {
        return Err("a lowercase email change must say the new address is unverified".into());
    }
    ensure(
        saved.html.contains("profile-send-verification"),
        "Profile still offers another confirmation link after the change",
    )?;
    let second = wait_mail(&mailbox, before_change).await?;
    let second_url = mail_link(&second).ok_or("confirmation link after the email change")?;
    ensure(
        second_url.contains("/verify-email/")
            && second
                .to
                .first()
                .is_some_and(|to| to.email == "sam.staff@example.test"),
        "changing the email sends a confirmation link to the new address",
    )?;
    let addr = serve(app).await?;
    let stale = get_page(&addr, &path_of(&first_url)).await?;
    ensure(
        stale.body.contains("Link unavailable") && !verified().await?,
        "a link for the previous address does not confirm the new one",
    )?;
    let opened = get_page(&addr, &path_of(&second_url)).await?;
    ensure(
        opened.status == 200
            && opened.body.contains("Email address confirmed")
            && opened.headers.iter().any(|line| {
                line.to_ascii_lowercase()
                    .starts_with("referrer-policy: strict-origin")
            })
            && verified().await?,
        "opening the confirmation link marks the new address verified and masks the token path",
    )?;
    let again = get_page(&addr, &path_of(&second_url)).await?;
    ensure(
        again.body.contains("Email address already confirmed"),
        "opening the confirmation link again reports it is already confirmed",
    )?;
    let mut tampered = path_of(&second_url);
    let last = tampered.pop().ok_or("token character")?;
    tampered.push(if last == '0' { '1' } else { '0' });
    let refused = get_page(&addr, &tampered).await?;
    ensure(
        refused.body.contains("Link unavailable") && verified().await?,
        "an altered confirmation link is refused and leaves the address verified",
    )?;
    let page = app
        .services
        .get::<PageService<Scope, Error>>("core/user.profile")?;
    let mut live = page
        .0
        .mount(PageRequest {
            db,
            operation: "profile",
            scope: Some(&scope),
            path: &Default::default(),
            query: &Default::default(),
            body: &[],
            framed: false,
        })
        .await?
        .ok_or("remounted viewer profile page")?;
    let after = live
        .update(LiveRequest {
            db,
            scope: &scope,
            credential: &login.token,
            input: LiveInput::Refresh,
        })
        .await?;
    ensure(
        !after.html.contains("profile-send-verification"),
        "Profile hides the confirmation link once the address is verified",
    )?;
    println!("PASS changed sign-in email confirmation");
    Ok(())
}

fn mail_count(mailbox: &bilibi_mail::Mailbox) -> usize {
    mailbox.entries().map(|entries| entries.len()).unwrap_or(0)
}

fn mail_link(message: &bilibi_mail::Parsed) -> Option<String> {
    message
        .text
        .as_deref()?
        .lines()
        .find(|line| line.starts_with("http"))
        .map(str::to_owned)
}

fn path_of(url: &str) -> String {
    url.split_once("://")
        .and_then(|(_, rest)| rest.find('/').map(|index| rest[index..].to_owned()))
        .unwrap_or_else(|| url.to_owned())
}

async fn wait_mail(mailbox: &bilibi_mail::Mailbox, before: usize) -> Result<bilibi_mail::Parsed> {
    for _ in 0..50 {
        if mail_count(mailbox) > before {
            let newest = mailbox.entries()?.into_iter().next().ok_or("newest mail")?;
            let wire = mailbox.read(&newest.id)?;
            return bilibi_mail::parse(wire.as_bytes(), &bilibi_mail::ParseLimits::default())
                .map_err(|error| format!("parse confirmation mail: {error}").into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err("no confirmation mail arrived".into())
}

async fn verified() -> Result<bool> {
    Ok(bilibi_walkthrough_fixture::checking()
        .await?
        .query_one(
            "SELECT email_verified_at IS NOT NULL FROM user_identities WHERE lower(email)='sam.staff@example.test'",
            &[],
        )
        .await?
        .get(0))
}

async fn serve(app: &bilibi_web::App) -> Result<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?.to_string();
    let app = app.clone();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            bilibi_web::staff_router(app)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    Ok(addr)
}

struct PageReply {
    status: u16,
    headers: Vec<String>,
    body: String,
}

async fn get_page(addr: &str, path: &str) -> Result<PageReply> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await?;
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: localhost:35588\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw).await;
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|status| status.parse().ok())
        .unwrap_or(0);
    Ok(PageReply {
        status,
        headers: lines.map(str::to_owned).collect(),
        body: body.to_owned(),
    })
}
