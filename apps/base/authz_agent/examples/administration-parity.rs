//! Role, field restriction and 2FA policy parity on a disposable database.
use bilibi_agent_api::{
    page::{Call, PageContracts},
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
};
use bilibi_authz::{
    grants::{Direct, Grants},
    restrictions::FieldRestrictions,
};
use bilibi_core::agent::{AgentAccess, AgentClaims, Decision, OAuthError, CLIENT_ID};
use bilibi_database::{Db, Error};
use bilibi_tenancy::{ProofFuture, Scope};
use serde_json::{json, Value};
use tokio_postgres::Transaction;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();
type Outcome<T = ()> = Result<T, Box<dyn std::error::Error>>;
struct AgentAuthority<'a> {
    access: &'a AgentAccess,
    claims: AgentClaims,
}
impl PlanAuthority for AgentAuthority<'_> {
    fn verify<'a>(&'a self, tx: &'a Transaction<'_>) -> ProofFuture<'a, PlanIdentity> {
        Box::pin(async move {
            let scope = self
                .access
                .prove(tx, &self.claims, true, "authz-parity", None)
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
fn check(label: &str, ok: bool) -> Outcome {
    println!("{label}: {}", if ok { "ok" } else { "FAILED" });
    if ok {
        Ok(())
    } else {
        Err(label.to_owned().into())
    }
}
async fn page(
    contracts: &PageContracts,
    db: &mut Db,
    scope: &Scope,
    token: &str,
    event: &str,
    key: &'static str,
    input: Value,
) -> Outcome<Value> {
    Ok(contracts
        .submit(
            db,
            &Call {
                scope,
                credential: token,
                service: "base/authz.pages",
                event,
                contract: key,
            },
            input,
        )
        .await?)
}
async fn agent(
    plans: &Plans,
    db: &mut Db,
    scope: &Scope,
    authority: &AgentAuthority<'_>,
    key: &str,
    input: Value,
) -> Outcome<Value> {
    let operations = [PlannedOperation {
        key: key.into(),
        input,
    }];
    let reviewed = plans.preview(db, authority, &operations).await?;
    check("agent preview accepted", reviewed["valid"] == true)?;
    Ok(plans.commit(db, scope, authority, &operations).await?)
}
#[tokio::main]
async fn main() -> Outcome {
    if std::env::var("BILIBI_DISPOSABLE_AUTHZ_PARITY").as_deref() != Ok("yes") {
        return Err(
            "Use a disposable migrated database and set BILIBI_DISPOSABLE_AUTHZ_PARITY=yes".into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut db = pool.open();
    bilibi_walkthrough_fixture::install(&mut db).await?;
    bilibi_walkthrough_fixture::set_instance_role(&db, "development").await?;
    let app = bilibi_web::App::new(&pool, "https://ai-parity-c.localhost")?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(&mut db).await?;
    let login = app
        .user
        .login(&mut db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let human = app.security.guard(&db, &login.token).await?;
    let access = app.services.get::<AgentAccess>("core/agent.grants")?;
    let device = access
        .start_device(&db, CLIENT_ID, "Authz parity walkthrough")
        .await?;
    access
        .decide(&mut db, &human, &device.user_code, Decision::Approve)
        .await?;
    db.get()
        .await?
        .execute(
            "UPDATE core_agent_devices SET next_poll_at=now() WHERE status='approved'",
            &[],
        )
        .await?;
    db.release();
    let tokens = access
        .exchange(&mut db, CLIENT_ID, &device.device_code)
        .await?;
    let claims = access.authenticate(&db, &tokens.access_token, None).await?;
    let scope = access.seal(&mut db, &claims, "authz-parity", None).await?;
    let authority = AgentAuthority {
        access: &access,
        claims,
    };
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let pages = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;
    let registry = app
        .services
        .get::<bilibi_agent_api::Registry>("base/agent_api.registry")?;
    let field_catalog = registry
        .read(
            &mut db,
            &scope,
            "base.authz_agent.field_restriction.read",
            &json!({}),
        )
        .await?;
    check(
        "agent discovers restrictable fields",
        field_catalog["result"]["catalog"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
    )?;
    let policy = registry
        .read(
            &mut db,
            &scope,
            "base.authz_agent.step_up_policy.read",
            &json!({}),
        )
        .await?;
    check(
        "agent reads 2FA requirements",
        policy["result"]["operations"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
    )?;
    let restrictions = app
        .services
        .get::<FieldRestrictions>("base/authz.field_restrictions")?;
    let step_up = app
        .services
        .get::<bilibi_step_up::StepUp>(bilibi_step_up::SERVICE)?;
    const ROLE: &str = "base.authz_agent.role.create";
    const FIELD: &str = "base.authz_agent.field_restriction.set";
    const REMOVE: &str = "base.authz_agent.field_restriction.remove";
    const POLICY: &str = "base.authz_agent.step_up_policy.set";
    let expected = json!({"tenant_window_minutes":30,"tenant_cap_hours":6});
    check(
        "tenant administrator reads only the tenant window",
        policy["result"]["window"] == expected,
    )?;
    page(
        &pages,
        &mut db,
        &human,
        &login.token,
        "save_field",
        POLICY,
        json!({"kind":"window","minutes":25,"hours":5,"expected":expected}),
    )
    .await?;
    let window = step_up.window(&human).await?;
    check(
        "browser saves the tenant window",
        window.tenant_window_minutes == 25 && window.tenant_cap_hours == 5,
    )?;
    let expected = json!({"tenant_window_minutes":25,"tenant_cap_hours":5});
    let operations = [PlannedOperation {
        key: POLICY.into(),
        input: json!({"kind":"window","minutes":20,"hours":4,"expected":expected}),
    }];
    let review = plans.preview(&mut db, &authority, &operations).await?;
    check(
        "tenant administrator reviews only the tenant window",
        review["valid"] == true && review["results"][0]["preview"]["result"]["before"] == expected,
    )?;
    plans
        .commit(&mut db, &scope, &authority, &operations)
        .await?;
    let window = step_up.window(&human).await?;
    check(
        "agent saves the tenant window",
        window.tenant_window_minutes == 20 && window.tenant_cap_hours == 4,
    )?;
    db.get().await?.execute("INSERT INTO user_bootstrap(id,tenant_name,company_name,company_code,admin_email,tenant_id,user_id,company_id,affiliation_settled_at) SELECT 1,t.name,c.name,c.code,i.email,t.id,u.id,c.id,now() FROM tenants t JOIN platform_operator o ON o.tenant_id=t.id AND o.singleton JOIN tenant_primary_companies pc ON pc.tenant_id=t.id JOIN companies c ON c.tenant_id=t.id AND c.id=pc.company_id JOIN users u ON u.tenant_id=t.id AND u.id=$1 JOIN user_identities i ON i.id=u.identity_id", &[&human.user()]).await?;
    db.release();
    let role_page = page(
        &pages,
        &mut db,
        &human,
        &login.token,
        "create-role",
        ROLE,
        json!({"name":"Browser parity role","company_id":1,"capabilities":[]}),
    )
    .await?;
    let role_agent = agent(
        &plans,
        &mut db,
        &scope,
        &authority,
        ROLE,
        json!({"name":"Agent parity role","company_id":1,"capabilities":[]}),
    )
    .await?;
    check(
        "browser and agent create roles",
        role_page["result"]["role_id"].is_i64()
            && role_agent["results"][0]["result"]["result"]["role_id"].is_i64(),
    )?;
    let role_id = role_page["result"]["role_id"].as_i64().ok_or("role id")?;
    let catalog = {
        let client = db.get().await?;
        bilibi_authz::field_catalog::tenant_catalog(&**client, &human).await?
    };
    db.release();
    let fields: Vec<(String, String)> = catalog
        .tables()
        .iter()
        .flat_map(|t| {
            t.fields
                .iter()
                .map(move |f| (t.id.to_owned(), f.id.to_string()))
        })
        .take(2)
        .collect();
    check("two restrictable fields available", fields.len() == 2)?;
    for (index, field) in fields.iter().enumerate() {
        let selected = vec![field.clone()];
        let expected = {
            let client = db.get().await?;
            restrictions
                .snapshot_on(&**client, &human, &selected)
                .await?
        };
        db.release();
        let input =
            json!({"fields":selected,"roles":[role_id],"mode":"withhold","expected":expected});
        if index == 0 {
            page(
                &pages,
                &mut db,
                &human,
                &login.token,
                "restrict",
                FIELD,
                input,
            )
            .await?;
        } else {
            agent(&plans, &mut db, &scope, &authority, FIELD, input).await?;
        }
    }
    let count: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM field_restrictions WHERE tenant_id=$1 AND role_id=$2",
            &[&human.tenant(), &role_id],
        )
        .await?
        .get(0);
    check("both paths persist field restrictions", count == 2)?;
    db.release();
    for (index, field) in fields.iter().enumerate() {
        let selected = vec![field.clone()];
        let expected = {
            let client = db.get().await?;
            restrictions
                .snapshot_on(&**client, &human, &selected)
                .await?
        };
        db.release();
        let input = json!({"fields":selected,"expected":expected});
        if index == 0 {
            page(
                &pages,
                &mut db,
                &human,
                &login.token,
                "remove",
                REMOVE,
                input,
            )
            .await?;
        } else {
            agent(&plans, &mut db, &scope, &authority, REMOVE, input).await?;
        }
    }
    let count: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM field_restrictions WHERE tenant_id=$1 AND role_id=$2",
            &[&human.tenant(), &role_id],
        )
        .await?
        .get(0);
    check("both paths remove field restrictions", count == 0)?;
    db.release();
    for (index, key) in [
        "base.authz.principal_role.set",
        "base.authz.role_capability.set",
    ]
    .iter()
    .enumerate()
    {
        let expected = {
            let client = db.get().await?;
            step_up.policy_snapshot_on(&**client, &human, key).await?
        };
        db.release();
        let input = json!({"kind":"mode","key":key,"mode":"every_time","expected":expected});
        if index == 0 {
            page(
                &pages,
                &mut db,
                &human,
                &login.token,
                "confirm",
                POLICY,
                input,
            )
            .await?;
        } else {
            agent(&plans, &mut db, &scope, &authority, POLICY, input).await?;
        }
    }
    let modes = step_up.rules(&human).await?;
    check(
        "both paths save 2FA operation policies",
        modes
            .iter()
            .filter(|r| {
                [
                    "base.authz.principal_role.set",
                    "base.authz.role_capability.set",
                ]
                .contains(&r.declared.operation.key)
                    && r.choice == Some(bilibi_step_up::Mode::EveryTime)
            })
            .count()
            == 2,
    )?;
    for (label, floor) in [("browser", true), ("agent", false)] {
        let key = "core.agent.connection.approve";
        let expected = {
            let client = db.get().await?;
            step_up.policy_snapshot_on(&**client, &human, key).await?
        };
        db.release();
        let input = json!({"kind":"floor","key":key,"floor":floor,"expected":expected});
        if label == "browser" {
            page(
                &pages,
                &mut db,
                &human,
                &login.token,
                "confirm",
                POLICY,
                input,
            )
            .await?;
        } else {
            agent(&plans, &mut db, &scope, &authority, POLICY, input).await?;
        }
        let saved = {
            let client = db.get().await?;
            step_up.policy_snapshot_on(&**client, &human, key).await?
        };
        db.release();
        check(
            &format!("{label} saves the installation floor"),
            saved["floor"] == floor,
        )?;
    }
    let mut prior_limits = (720, 24);
    for (label, minutes, hours) in [("browser", 600, 20), ("agent", 500, 18)] {
        let (previous_minutes, previous_hours) = prior_limits;
        let expected = json!({
            "tenant_window_minutes":20,"tenant_cap_hours":4,
            "window_limit_minutes":previous_minutes,"cap_limit_hours":previous_hours,
        });
        let policy = registry
            .read(
                &mut db,
                &scope,
                "base.authz_agent.step_up_policy.read",
                &json!({}),
            )
            .await?;
        check(
            "installation owner reads both limits",
            policy["result"]["window"] == expected,
        )?;
        let input = json!({"kind":"limits","minutes":minutes,"hours":hours,"expected":expected});
        if label == "browser" {
            page(
                &pages,
                &mut db,
                &human,
                &login.token,
                "save_field",
                POLICY,
                input,
            )
            .await?;
        } else {
            agent(&plans, &mut db, &scope, &authority, POLICY, input).await?;
        }
        let window = step_up.window(&human).await?;
        check(
            &format!("{label} saves the installation limits"),
            window.window_limit_minutes == minutes && window.cap_limit_hours == hours,
        )?;
        prior_limits = (minutes, hours);
    }
    let expected_events = [
        ("authz.field_restriction.removed", 1),
        ("authz.field_restriction.set", 1),
        ("authz.role.create", 1),
        ("base.step_up.policy.update", 4),
    ];
    let keys: Vec<_> = expected_events.iter().map(|(event, _)| *event).collect();
    let events: Vec<(String, i64, i64)> = db
        .get()
        .await?
        .query(
            "SELECT event,count(*) FILTER (WHERE payload->>'agent_connection' IS NULL),count(*) FILTER (WHERE payload->>'agent_connection' IS NOT NULL) FROM base_audit_actions WHERE tenant_id=$1 AND actor_id=$2 AND event=ANY($3) GROUP BY event ORDER BY event",
            &[&human.tenant(), &human.user(), &keys],
        )
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect();
    check(
        "each channel records the original audit events",
        events
            .iter()
            .map(|(event, browser, agent)| (event.as_str(), *browser, *agent))
            .eq(expected_events.map(|(event, count)| (event, count, count))),
    )?;
    db.release();
    let selected = vec![fields[0].clone()];
    let expected = {
        let client = db.get().await?;
        restrictions
            .snapshot_on(&**client, &human, &selected)
            .await?
    };
    db.release();
    let op = [PlannedOperation {
        key: FIELD.into(),
        input: json!({"fields":selected,"roles":[role_id],"mode":"withhold","expected":expected}),
    }];
    plans.preview(&mut db, &authority, &op).await?;
    grants
        .set_direct(
            &mut db,
            &human,
            human.user(),
            "admin.authz.field.manage",
            Some(Direct::Deny),
        )
        .await?;
    check(
        "revoked field permission refuses the agent read",
        registry
            .read(
                &mut db,
                &scope,
                "base.authz_agent.field_restriction.read",
                &json!({}),
            )
            .await
            .is_err(),
    )?;
    check(
        "permission revoked after review refuses the field write",
        matches!(plans.commit(&mut db, &scope, &authority, &op).await, Err(bilibi_agent_api::Error::PlanRejected(ref results)) if results[0]["error"]["code"] == "missing_capability"),
    )?;
    grants
        .set_direct(
            &mut db,
            &human,
            human.user(),
            "admin.authz.field.manage",
            None,
        )
        .await?;
    let denied_role = [PlannedOperation {
        key: ROLE.into(),
        input: json!({"name":"Refused role","company_id":1,"capabilities":[]}),
    }];
    plans.preview(&mut db, &authority, &denied_role).await?;
    grants
        .set_direct(
            &mut db,
            &human,
            human.user(),
            "admin.authz.role.create",
            Some(Direct::Deny),
        )
        .await?;
    check(
        "revoked role-create permission refuses the reviewed write",
        matches!(plans.commit(&mut db, &scope, &authority, &denied_role).await, Err(bilibi_agent_api::Error::PlanRejected(ref results)) if results[0]["error"]["code"] == "missing_capability"),
    )?;
    grants
        .set_direct(
            &mut db,
            &human,
            human.user(),
            "admin.authz.role.create",
            None,
        )
        .await?;
    let expected = {
        let client = db.get().await?;
        step_up
            .policy_snapshot_on(&**client, &human, "base.authz.principal_role.set")
            .await?
    };
    db.release();
    let denied_policy = [PlannedOperation {
        key: POLICY.into(),
        input: json!({"kind":"mode","key":"base.authz.principal_role.set","mode":"on","expected":expected}),
    }];
    plans.preview(&mut db, &authority, &denied_policy).await?;
    grants
        .set_direct(
            &mut db,
            &human,
            human.user(),
            "admin.authz.step-up.manage",
            Some(Direct::Deny),
        )
        .await?;
    check(
        "revoked 2FA permission refuses the agent read",
        registry
            .read(
                &mut db,
                &scope,
                "base.authz_agent.step_up_policy.read",
                &json!({}),
            )
            .await
            .is_err(),
    )?;
    check(
        "revoked 2FA-management permission refuses the reviewed policy",
        matches!(plans.commit(&mut db, &scope, &authority, &denied_policy).await, Err(bilibi_agent_api::Error::PlanRejected(ref results)) if results[0]["error"]["code"] == "missing_capability"),
    )?;
    grants
        .set_direct(
            &mut db,
            &human,
            human.user(),
            "admin.authz.step-up.manage",
            None,
        )
        .await?;
    let selected = vec![fields[0].clone()];
    let expected = {
        let client = db.get().await?;
        restrictions
            .snapshot_on(&**client, &human, &selected)
            .await?
    };
    db.release();
    let stale_input =
        json!({"fields":selected,"roles":[role_id],"mode":"withhold","expected":expected});
    agent(
        &plans,
        &mut db,
        &scope,
        &authority,
        FIELD,
        stale_input.clone(),
    )
    .await?;
    let stale = [PlannedOperation {
        key: FIELD.into(),
        input: stale_input,
    }];
    check(
        "changed field snapshot refuses a stale review",
        plans.preview(&mut db, &authority, &stale).await?["valid"] == false,
    )?;
    let expected = {
        let client = db.get().await?;
        restrictions
            .snapshot_on(&**client, &human, &selected)
            .await?
    };
    db.release();
    let denied_remove = [PlannedOperation {
        key: REMOVE.into(),
        input: json!({"fields":selected,"expected":expected}),
    }];
    plans.preview(&mut db, &authority, &denied_remove).await?;
    grants
        .set_direct(
            &mut db,
            &human,
            human.user(),
            "admin.authz.field.manage",
            Some(Direct::Deny),
        )
        .await?;
    check(
        "revoked field permission refuses the reviewed removal",
        matches!(plans.commit(&mut db, &scope, &authority, &denied_remove).await, Err(bilibi_agent_api::Error::PlanRejected(ref results)) if results[0]["error"]["code"] == "missing_capability"),
    )?;
    grants
        .set_direct(
            &mut db,
            &human,
            human.user(),
            "admin.authz.field.manage",
            None,
        )
        .await?;
    let after = {
        let client = db.get().await?;
        restrictions
            .snapshot_on(&**client, &human, &selected)
            .await?
    };
    db.release();
    check(
        "refused removal leaves the restriction intact",
        after == expected,
    )?;
    bilibi_walkthrough_fixture::set_instance_role(&db, "production").await?;
    let expected = {
        let client = db.get().await?;
        step_up
            .policy_snapshot_on(&**client, &human, "base.authz.principal_role.set")
            .await?
    };
    db.release();
    let protected = [PlannedOperation {
        key: POLICY.into(),
        input: json!({"kind":"mode","key":"base.authz.principal_role.set","mode":"on","expected":expected}),
    }];
    plans.preview(&mut db, &authority, &protected).await?;
    check(
        "2FA policy refuses a write without the required factor",
        matches!(
            plans.commit(&mut db, &scope, &authority, &protected).await,
            Err(bilibi_agent_api::Error::Backend(
                Error::StepUpRequired { .. }
            ))
        ),
    )?;
    let protected_role = [PlannedOperation {
        key: ROLE.into(),
        input: json!({"name":"Protected agent role","company_id":1,"capabilities":["admin.company.view"]}),
    }];
    plans.preview(&mut db, &authority, &protected_role).await?;
    check(
        "role creation with permissions requires 2FA for the agent",
        matches!(
            plans
                .commit(&mut db, &scope, &authority, &protected_role)
                .await,
            Err(bilibi_agent_api::Error::Backend(
                Error::StepUpRequired { .. }
            ))
        ),
    )?;
    let call = Call {
        scope: &human,
        credential: &login.token,
        service: "base/authz.pages",
        event: "create-role",
        contract: ROLE,
    };
    check("role creation with permissions requires 2FA on the browser path", matches!(pages.submit(&mut db, &call, json!({"name":"Protected browser role","company_id":1,"capabilities":["admin.company.view"]})).await, Err(bilibi_agent_api::Error::Backend(Error::StepUpRequired { .. }))))?;
    println!("Authorization parity walkthrough complete.");
    Ok(())
}
