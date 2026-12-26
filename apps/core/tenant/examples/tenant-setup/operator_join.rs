//! The operator joins a tenant as staff while creating it, the customer's own
//! person owning it: what they get, what both trails say and what stays closed.
use super::first_owner::Fixture;
use super::{Checks, Error};
use bilibi_agent_api::plans::PlannedOperation;
use bilibi_database::Db;
use serde_json::{json, Value};

const CREATE: &str = "core.tenant.tenant.create";

async fn create(
    db: &mut Db,
    fixture: &Fixture<'_>,
    name: &str,
    owner: Option<&str>,
) -> Result<Value, String> {
    let mut input =
        json!({"name": name, "primary_company": format!("{name} Trading"), "join_as_staff": true});
    if let Some(owner) = owner {
        input["owner_email"] = json!(owner);
    }
    fixture
        .plans
        .commit(
            db,
            fixture.operator,
            fixture.browser,
            &[PlannedOperation {
                key: CREATE.into(),
                input,
            }],
        )
        .await
        .map(|done| done["results"][0]["result"]["result"].clone())
        .map_err(|error| match error {
            bilibi_agent_api::Error::PlanRejected(results) => results.to_string(),
            other => format!("{other:?}"),
        })
}

/// The roles `user` holds in `tenant`, by code.
async fn roles(db: &Db, tenant: i64, user: i64) -> Result<Vec<String>, Error> {
    Ok(db
        .get()
        .await?
        .query(
            "SELECT r.code FROM principal_roles p JOIN roles r ON r.tenant_id=p.tenant_id AND r.id=p.role_id WHERE p.tenant_id=$1 AND p.user_id=$2 ORDER BY r.code",
            &[&tenant, &user],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

pub(super) async fn check(
    db: &mut Db,
    checks: &mut Checks,
    fixture: &Fixture<'_>,
) -> Result<(), Error> {
    println!("== 5f. the operator joins a new tenant as staff; the customer owns it");
    let own = create(db, fixture, "Eastwind", Some(&fixture.operator.email)).await;
    println!("  own address as owner too: {own:?}");
    checks.check(
        "joining as staff with one's own address as owner is refused on owner_email",
        own.is_err_and(|reason| reason.contains("owner_email")),
    );
    let left: i64 = db
        .get()
        .await?
        .query_one("SELECT count(*) FROM tenants WHERE name='Eastwind'", &[])
        .await?
        .get(0);
    checks.check("that refusal created no tenant", left == 0);

    let contact = "UPDATE users SET work_email=$3 WHERE tenant_id=$1 AND id=$2";
    let operator = (fixture.operator.tenant(), fixture.operator.user());
    db.get()
        .await?
        .execute(
            contact,
            &[&operator.0, &operator.1, &Some("ops@example.test")],
        )
        .await?;
    let made = create(db, fixture, "Eastwind", Some("owner@eastwind.example.test")).await?;
    db.get()
        .await?
        .execute(contact, &[&operator.0, &operator.1, &None::<&str>])
        .await?;
    println!("  staff {}", made["staff"]);
    let id = |value: &Value| value.as_i64().unwrap_or_default();
    let (tenant, user, owner, company) = (
        id(&made["tenant"]["id"]),
        id(&made["staff"]["user_id"]),
        id(&made["owner"]["user_id"]),
        id(&made["companies"][0]["id"]),
    );
    let carried: Option<String> = db
        .get()
        .await?
        .query_one(
            "SELECT work_email FROM users WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &user],
        )
        .await?
        .get(0);
    checks.check(
        "the new membership keeps the operator's work email",
        carried.as_deref() == Some("ops@example.test"),
    );
    checks.check(
        "the operator holds Staff and nothing else",
        roles(db, tenant, user).await? == ["staff"],
    );
    checks.check(
        "the invited person holds Tenant Owner",
        roles(db, tenant, owner).await? == ["tenant_owner"],
    );
    let trails = db
        .get()
        .await?
        .query(
            "SELECT tenant_id,actor_tenant_id,payload->>'summary' FROM base_audit_actions WHERE event='user.operator.joined_as_staff' AND actor_id=$1 AND (payload->'context'->>'tenant_id')::bigint=$2 ORDER BY tenant_id",
            &[&fixture.operator.user(), &tenant],
        )
        .await?;
    for row in &trails {
        println!(
            "  trail of tenant {}: {}",
            row.get::<_, i64>(0),
            row.get::<_, String>(2)
        );
    }
    checks.check(
        "both the operator's and the new tenant's audit trail name who joined",
        trails.len() == 2
            && trails[0].get::<_, i64>(0) == fixture.operator.tenant()
            && trails[1].get::<_, i64>(0) == tenant
            && trails[1].get::<_, Option<i64>>(1) == Some(fixture.operator.tenant()),
    );

    let setup = fixture.setup(db, tenant).await?;
    let owner_role: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=$1 AND code='tenant_owner'",
            &[&tenant],
        )
        .await?
        .get(0);
    let authority = fixture.plans.tenant_setup(fixture.browser, tenant);
    let raised = fixture
        .plans
        .commit(
            db,
            &setup,
            &authority,
            &[PlannedOperation {
                key: "base.authz_agent.principal_role.set".into(),
                input: json!({"user_id": user, "role_id": owner_role, "assigned": true}),
            }],
        )
        .await;
    let direct = fixture
        .plans
        .commit(
            db,
            &setup,
            &authority,
            &[PlannedOperation {
                key: "base.authz_agent.principal_capability.set".into(),
                input: json!({"user_id": user, "capability": "admin.authz.role.update", "rule": "allow"}),
            }],
        )
        .await;
    let refusal = |result: &Result<Value, bilibi_agent_api::Error>| match result {
        Err(bilibi_agent_api::Error::PlanRejected(results)) => results.to_string(),
        other => format!("{other:?}"),
    };
    let reason = refusal(&raised);
    println!("  giving oneself Tenant Owner from setup: {reason}");
    checks.check(
        "the operator cannot give their own account another role from setup",
        reason.contains("your own account in that tenant")
            && roles(db, tenant, user).await? == ["staff"],
    );

    let reason = refusal(&direct);
    println!("  giving oneself a direct permission: {reason}");
    checks.check(
        "nor a direct permission",
        reason.contains("your own account in that tenant"),
    );

    // A Tenant Owner assignment whose dates have passed owns nothing, so it
    // opens no way back to a lasting one.
    db.get()
        .await?
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id,valid_from,valid_until) VALUES($1,$2,$3,current_date-10,current_date-2)",
            &[&tenant, &user, &owner_role],
        )
        .await?;
    let lapsed = fixture
        .plans
        .commit(
            db,
            &setup,
            &authority,
            &[PlannedOperation {
                key: "base.authz_agent.principal_role.set".into(),
                input: json!({"user_id": user, "role_id": owner_role, "assigned": true}),
            }],
        )
        .await;
    let lapsed_direct = fixture
        .plans
        .commit(
            db,
            &setup,
            &authority,
            &[PlannedOperation {
                key: "base.authz_agent.principal_capability.set".into(),
                input: json!({"user_id": user, "capability": "admin.authz.role.update", "rule": "allow"}),
            }],
        )
        .await;
    let reason = refusal(&lapsed);
    println!("  with an ownership that has ended: {reason}");
    checks.check(
        "an ownership that has ended lets the operator give themselves neither a role nor a permission",
        reason.contains("your own account in that tenant")
            && refusal(&lapsed_direct).contains("your own account in that tenant"),
    );
    db.get()
        .await?
        .execute(
            "DELETE FROM principal_roles WHERE tenant_id=$1 AND user_id=$2 AND role_id=$3",
            &[&tenant, &user, &owner_role],
        )
        .await?;

    let enter = async |db: &Db, tenant: i64, user: i64| {
        let client = db.get().await?;
        fixture
            .authentication
            .authenticate(&**client, tenant, user, String::new())
            .await
    };
    let entered = enter(db, tenant, user).await?;
    let seated = fixture.users.seat_acting_member(db, &entered).await?;
    let desk: bool = db
        .get()
        .await?
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM users u JOIN user_desks d ON d.tenant_id=u.tenant_id AND d.person_id=u.person_id WHERE u.tenant_id=$1 AND u.id=$2 AND d.company_id=$3)",
            &[&tenant, &user, &company],
        )
        .await?
        .get(0);
    checks.check(
        "their first visit gives them a desk in the primary company",
        seated && desk,
    );
    let again = enter(db, tenant, user).await?;
    checks.check(
        "a second visit seats nobody twice",
        !fixture.users.seat_acting_member(db, &again).await?,
    );

    println!("== 5g. joining before there is an owner, and losing the role");
    let made = create(db, fixture, "Westwind", None).await?;
    let (tenant, user, company) = (
        id(&made["tenant"]["id"]),
        id(&made["staff"]["user_id"]),
        id(&made["companies"][0]["id"]),
    );
    checks.check("nobody owns it yet", made["owner"].is_null());
    let setup = fixture.setup(db, tenant).await?;
    let authority = fixture.plans.tenant_setup(fixture.browser, tenant);
    let invited = fixture
        .plans
        .commit(
            db,
            &setup,
            &authority,
            &[PlannedOperation {
                key: "core.user.invitation.create".into(),
                input: json!({"name": "Owner", "email": "owner@westwind.example.test", "roles": ["tenant_owner"]}),
            }],
        )
        .await;
    checks.check(
        "its owner can be invited afterwards from its setup",
        invited.is_ok(),
    );
    db.get()
        .await?
        .execute(
            "DELETE FROM principal_roles WHERE tenant_id=$1 AND user_id=$2",
            &[&tenant, &user],
        )
        .await?;
    let desk = fixture.desk(db, &setup, company, user).await;
    println!("  a desk from setup without the Staff role: {desk:?}");
    checks.check(
        "without the Staff role setup gives them no desk either",
        desk.is_err_and(|reason| reason.contains("no longer has the Staff role")),
    );
    let entered = enter(db, tenant, user).await?;
    checks.check(
        "without the Staff role the first visit gives no desk",
        !fixture.users.seat_acting_member(db, &entered).await?,
    );
    Ok(())
}
