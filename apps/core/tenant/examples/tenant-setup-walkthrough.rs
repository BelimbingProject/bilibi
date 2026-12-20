//! Proof of ADR 36 on a disposable migrated database: the platform operator
//! runs another tenant's setup without a membership there, and that tenant's
//! business records stay refused. It calls the real owners (Tenancy's
//! tenant-setup scope, the operation registry and plans, Core User's
//! invitations, Core Company's own fields) and exits non-zero when a check
//! fails. Never prints a token or a code.
use bilibi_agent_api::{
    plans::{PlanAuthority, PlanIdentity, PlannedOperation, Plans},
    Registry,
};
use bilibi_database_pool::pool;
use bilibi_tenancy::{Authentication, ProofFuture, Scope};
use serde_json::{json, Value};
use tokio_postgres::Transaction;
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

#[path = "tenant-setup/first_owner.rs"]
mod first_owner;
#[path = "tenant-setup/operator_join.rs"]
mod operator_join;

type Error = Box<dyn std::error::Error>;

/// The operator's browser session as a plan's credential.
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

#[derive(Default)]
struct Checks {
    failed: Vec<String>,
}
impl Checks {
    fn check(&mut self, label: &str, ok: bool) {
        println!("  [{}] {label}", if ok { "ok" } else { "FAILED" });
        if !ok {
            self.failed.push(label.to_owned());
        }
    }
}

const CUSTOMER: i64 = 2;

#[tokio::main]
async fn main() -> Result<(), Error> {
    if std::env::var("BILIBI_TENANT_DEMO").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_TENANT_DEMO=disposable and DATABASE_URL to a disposable migrated database"
                .into(),
        );
    }
    let pool = pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_database::migrate(db, &bilibi_module_registry::discover()?).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    db.get()
        .await?
        .batch_execute(
            "DELETE FROM platform_operator; INSERT INTO platform_operator(singleton,tenant_id) VALUES(true,1)",
        )
        .await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35574")?;
    // The fixture enrols no authenticator; the browser proof exercises 2FA.
    app.services
        .get::<bilibi_step_up::StepUp>(bilibi_step_up::SERVICE)?
        .set_enforced(false);
    let plans = app.services.get::<Plans>("base/agent_api.plans")?;
    let registry = app.services.get::<Registry>("base/agent_api.registry")?;
    let authentication = app
        .services
        .get::<Authentication>("base/tenancy.authentication")?;
    let users = app
        .services
        .get::<bilibi_user::UserService>("core/user.accounts")?;
    let password = bilibi_walkthrough_fixture::PASSWORD;
    let mut checks = Checks::default();

    // The operator: tenant 1's full-access administrator, who is not a
    // member of tenant 2.
    let login = app.user.login(db, "admin@example.test", password).await?;
    let operator = app.security.guard(db, &login.token).await?;
    let browser = Browser {
        app: &app,
        token: &login.token,
    };
    let seal = async |db: &bilibi_database::Db, scope: &Scope, tenant: i64| {
        let client = db.get().await?;
        authentication
            .for_tenant_setup(&**client, scope, tenant)
            .await
    };

    println!("== 1. the operator seals tenant {CUSTOMER}'s setup without a membership there");
    let setup = seal(db, &operator, CUSTOMER).await?;
    println!(
        "  tenant {} ({}), actor user {} of tenant {}",
        setup.tenant(),
        setup.tenant_name,
        setup.user(),
        setup.setup_operator().map_or(0, Scope::tenant)
    );
    checks.check(
        "the setup scope is tenant 2's and its actor is the operator",
        setup.tenant() == CUSTOMER && setup.setup_operator().map(Scope::tenant) == Some(1),
    );
    let own = seal(db, &operator, 1).await;
    checks.check(
        "the operator's own tenant is refused (Invalid)",
        matches!(own, Err(bilibi_database::Error::Invalid)),
    );
    let unknown = seal(db, &operator, 999_999).await;
    checks.check(
        "an unknown tenant is refused (NotFound)",
        matches!(unknown, Err(bilibi_database::Error::NotFound)),
    );
    let member_login = app
        .user
        .login(db, "manager@other.example.test", password)
        .await?;
    let member = app.security.guard(db, &member_login.token).await?;
    let not_operator = seal(db, &member, 1).await;
    checks.check(
        "a tenant 2 administrator, not the operator, cannot seal one (Forbidden)",
        matches!(not_operator, Err(bilibi_database::Error::Forbidden)),
    );

    println!("== 2. setup reads are admitted, business reads are refused");
    let listed = registry
        .read(db, &setup, "core.company.list", &json!({}))
        .await;
    let names: Vec<String> = listed
        .as_ref()
        .ok()
        .and_then(|value| value["result"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|company| company["name"].as_str().map(str::to_owned))
        .collect();
    println!("  core.company.list: {names:?}");
    checks.check(
        "core.company.list reads tenant 2's companies only",
        listed.is_ok() && names == ["Private other-tenant company"],
    );
    for business in ["core.person.list", "core.activity.list"] {
        let refused = registry.read(db, &setup, business, &json!({})).await;
        println!("  {business}: {:?}", refused.as_ref().err());
        checks.check(
            &format!("{business} is refused"),
            matches!(
                refused,
                Err(bilibi_agent_api::Error::Forbidden
                    | bilibi_agent_api::Error::Backend(bilibi_database::Error::Forbidden))
            ),
        );
    }
    let reason: Option<String> = db
        .get()
        .await?
        .query_opt(
            "SELECT reason FROM authz_decision_log WHERE tenant_id=$1 AND user_id=$2 AND capability LIKE 'admin.person%' ORDER BY id DESC LIMIT 1",
            &[&CUSTOMER, &operator.user()],
        )
        .await?
        .map(|row| row.get(0));
    println!("  decision log in tenant 2: {reason:?}");
    checks.check(
        "the refusal is recorded in tenant 2 as business data",
        reason.as_deref() == Some(bilibi_authz::BUSINESS_DATA),
    );
    let pins = registry
        .read(db, &setup, "core.user.pins.read", &json!({}))
        .await;
    checks.check(
        "a self-service contract (core.user.pins.read) is refused",
        matches!(
            pins,
            Err(bilibi_agent_api::Error::Forbidden
                | bilibi_agent_api::Error::Backend(bilibi_database::Error::Forbidden))
        ),
    );

    println!("== 2b. a trade organisation stays closed: only the tenant's own companies");
    // A company of tenant 2 outside its primary company's hierarchy and with
    // no desk: one of its customers or suppliers, recorded as fixture data.
    let trade: i64 = db
        .get()
        .await?
        .query_one(
            "INSERT INTO companies(tenant_id,name,code,status) VALUES($1,'Trade customer of tenant 2','trade_customer_t2','active') RETURNING id",
            &[&CUSTOMER],
        )
        .await?
        .get(0);
    let listed = registry
        .read(db, &setup, "core.company.list", &json!({}))
        .await;
    let ids: Vec<i64> = listed
        .as_ref()
        .ok()
        .and_then(|value| value["result"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|company| company["id"].as_i64())
        .collect();
    checks.check(
        "core.company.list leaves the trade organisation out",
        listed.is_ok() && !ids.contains(&trade) && ids.contains(&100),
    );
    let forbidden = |result: &Result<Value, bilibi_agent_api::Error>| {
        matches!(
            result,
            Err(bilibi_agent_api::Error::Forbidden
                | bilibi_agent_api::Error::Backend(bilibi_database::Error::Forbidden))
        )
    };
    let get = registry
        .read(db, &setup, "core.company.get", &json!({"company_id":trade}))
        .await;
    checks.check(
        "core.company.get refuses the trade organisation",
        forbidden(&get),
    );
    let own = registry
        .read(db, &setup, "core.company.get", &json!({"company_id":100}))
        .await;
    checks.check(
        "core.company.get reads the tenant's own company",
        own.is_ok(),
    );
    let relationships = registry
        .read(
            db,
            &setup,
            "core.company.relationship.list",
            &json!({"company_id":100}),
        )
        .await;
    println!(
        "  core.company.relationship.list: {:?}",
        relationships.as_ref().err()
    );
    checks.check(
        "core.company.relationship.list is refused",
        forbidden(&relationships),
    );

    println!("== 3. invite two people with a role, from the operator's own scope");
    let role: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=$1 AND code='manager'",
            &[&CUSTOMER],
        )
        .await?
        .get(0);
    for (name, email) in [
        ("Nur Aina", "nur.aina@customer.example.test"),
        ("Wei Ming", "wei.ming@customer.example.test"),
    ] {
        let invited = users
            .invite_member(
                db,
                &setup,
                &bilibi_user::InvitationInput {
                    name: name.into(),
                    email: email.into(),
                    roles: vec![role],
                    companies: vec![100],
                },
            )
            .await;
        checks.check(
            &format!("{name} is invited with the manager role"),
            invited.is_ok(),
        );
        if let Err(error) = invited {
            println!("  {error:?}");
        }
    }
    let own_sign_in = users
        .invite_member(
            db,
            &setup,
            &bilibi_user::InvitationInput {
                name: "Alex Admin".into(),
                email: "admin@example.test".into(),
                roles: Vec::new(),
                companies: vec![100],
            },
        )
        .await;
    checks.check(
        "the operator's own sign-in is refused",
        matches!(
            own_sign_in,
            Err(bilibi_user::InvitationError::Validation(_))
        ),
    );
    let rows = db
        .get()
        .await?
        .query(
            "SELECT v.email, v.invited_by IS NULL, EXISTS(SELECT 1 FROM principal_roles p WHERE p.tenant_id=v.tenant_id AND p.user_id=v.user_id AND p.role_id=$2) FROM user_invitations v WHERE v.tenant_id=$1 AND v.revoked_at IS NULL ORDER BY v.id",
            &[&CUSTOMER, &role],
        )
        .await?;
    for row in &rows {
        println!(
            "  invitation {}: inviter none={} role given={}",
            row.get::<_, String>(0),
            row.get::<_, bool>(1),
            row.get::<_, bool>(2)
        );
    }
    checks.check(
        "both invitations are in tenant 2, name no inviter and carry the role",
        rows.len() == 2 && rows.iter().all(|row| row.get::<_, bool>(1) && row.get(2)),
    );

    println!("== 3b. invite and list over the plan door, as the operator's AI connection does");
    let authority = plans.tenant_setup(&browser, CUSTOMER);
    let invited = plans
        .commit(
            db, &setup,
            &authority,
            &[PlannedOperation {
                key: "core.user.invitation.create".into(),
                input: json!({"name":"Siti Rahman","email":"siti.rahman@customer.example.test","role_ids":[role],"company_id":100}),
            }],
        )
        .await;
    println!(
        "  core.user.invitation.create: {:?}",
        invited.as_ref().err()
    );
    checks.check(
        "core.user.invitation.create invites into tenant 2",
        invited.is_ok(),
    );
    let assigned: bool = db
        .get()
        .await?
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM user_invitations v JOIN principal_roles p ON p.tenant_id=v.tenant_id AND p.user_id=v.user_id WHERE v.tenant_id=$1 AND v.email=$2 AND p.role_id=$3)",
            &[&CUSTOMER, &"siti.rahman@customer.example.test", &role],
        )
        .await?
        .get(0);
    checks.check("the plan assigns the manager role by ID", assigned);
    let open = registry
        .read(db, &setup, "core.user.invitation.list", &json!({}))
        .await;
    let addresses = open
        .as_ref()
        .map(|value| value.to_string())
        .unwrap_or_default();
    checks.check(
        "core.user.invitation.list shows tenant 2's three open invitations",
        ["nur.aina@", "wei.ming@", "siti.rahman@"]
            .iter()
            .all(|address| addresses.contains(address)),
    );

    println!("== 4. edit the company's registration number over the plan door");
    let version: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT version FROM companies WHERE tenant_id=$1 AND id=100",
            &[&CUSTOMER],
        )
        .await?
        .get(0);
    let saved = plans
        .commit(
            db, &setup,
            &authority,
            &[PlannedOperation {
                key: "core.company.update".into(),
                input: json!({"company_id":100,"version":version,"fields":{"registration_number":"202601234567"}}),
            }],
        )
        .await;
    let registration: Option<String> = db
        .get()
        .await?
        .query_one(
            "SELECT registration_number FROM companies WHERE tenant_id=$1 AND id=100",
            &[&CUSTOMER],
        )
        .await?
        .get(0);
    println!(
        "  saved: {:?}, registration number now {registration:?}",
        saved.as_ref().err()
    );
    checks.check(
        "the registration number is saved",
        saved.is_ok() && registration.as_deref() == Some("202601234567"),
    );

    println!("== 5. a tenant setting through the plan door, as an agent would");
    let settings = registry
        .read(db, &setup, "base.settings_editor.tenant.list", &json!({}))
        .await?;
    let directory = registry
        .read(
            db,
            &operator,
            bilibi_tenant::LIST,
            &json!({"page_size":100}),
        )
        .await?;
    let listed = directory["result"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|tenant| tenant["id"] == CUSTOMER);
    let expected = {
        let client = db.get().await?;
        bilibi_company::primary_company(&**client, CUSTOMER)
            .await?
            .map(|company| company.display_name)
    };
    checks.check(
        "tenant directory reports the explicitly assigned primary company",
        listed.is_some_and(|tenant| tenant["primary_company"] == json!(expected)),
    );
    checks.check(
        "delegated settings report a restore default and never expose secret values",
        settings["result"]["settings"]
            .as_array()
            .is_some_and(|rows| {
                !rows.is_empty()
                    && rows.iter().all(|row| {
                        row.get("default_value").is_some()
                            && (row["secret"] != true || row["default_value"].is_null())
                    })
            }),
    );
    let text = settings["result"]["settings"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|setting| {
            setting["set_supported"] == true
                && setting["secret"] != true
                && (setting["value"].is_string() || setting["value"].is_null())
                && setting["limits"].get("choices").is_none()
        })
        .and_then(|setting| setting["key"].as_str().map(str::to_owned));
    match text {
        Some(key) => {
            let committed = plans
                .commit(
                    db,
                    &setup,
                    &authority,
                    &[PlannedOperation {
                        key: "base.settings_editor.tenant.set".into(),
                        input: json!({"key":key,"value":"Other Workspace Sdn Bhd"}),
                    }],
                )
                .await;
            println!("  {key}: {:?}", committed.as_ref().err());
            checks.check("the tenant setting is set", committed.is_ok());
        }
        None => checks.check("a text tenant setting exists to set", false),
    }

    println!("== 5b. desk assignment is tenant setup for the operator, never for Staff");
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    let client = db.get().await?;
    let manager_person: i64 = client
        .query_one(
            "INSERT INTO persons(tenant_id,code,name,kind,email) VALUES($1,'other_manager','Other Manager','human','manager@other.example.test') RETURNING id",
            &[&CUSTOMER],
        )
        .await?
        .get(0);
    client
        .execute(
            "UPDATE users SET person_id=$2 WHERE tenant_id=$1 AND id=5",
            &[&CUSTOMER, &manager_person],
        )
        .await?;
    let desk_set = plans
        .commit(
            db,
            &setup,
            &authority,
            &[PlannedOperation {
                key: "core.user.desk.set".into(),
                input: json!({"company_id": 100, "person_id": manager_person, "assigned": true}),
            }],
        )
        .await;
    println!(
        "  operator core.user.desk.set: {:?}",
        desk_set.as_ref().err()
    );
    let desk_exists: bool = db
        .get()
        .await?
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM user_desks WHERE tenant_id=$1 AND person_id=$2 AND company_id=100)",
            &[&CUSTOMER, &manager_person],
        )
        .await?
        .get(0);
    checks.check(
        "the setup operator assigns a desk in tenant 2's own company",
        desk_set.is_ok() && desk_exists,
    );
    let plan_forbidden = |result: &Result<Value, bilibi_agent_api::Error>| match result {
        Err(bilibi_agent_api::Error::PlanRejected(results)) => {
            results[0]["error"]["code"] == "missing_capability"
        }
        Err(
            bilibi_agent_api::Error::Forbidden
            | bilibi_agent_api::Error::Backend(bilibi_database::Error::Forbidden),
        ) => true,
        _ => false,
    };
    let trade_desk = plans
        .commit(
            db,
            &setup,
            &authority,
            &[PlannedOperation {
                key: "core.user.desk.set".into(),
                input: json!({"company_id": trade, "person_id": manager_person, "assigned": true}),
            }],
        )
        .await;
    checks.check(
        "core.user.desk.set refuses a trade organisation for the setup operator",
        plan_forbidden(&trade_desk),
    );
    let manager_version: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT version FROM users WHERE tenant_id=$1 AND id=5",
            &[&CUSTOMER],
        )
        .await?
        .get(0);
    let rename_refused = users
        .update_account(
            db,
            &setup,
            5,
            manager_version,
            bilibi_user::AccountField::Name,
            "Renamed by operator",
        )
        .await;
    checks.check(
        "admin.user.update stays closed to the setup operator",
        matches!(
            rename_refused,
            Err(bilibi_user::AccountError::Access(
                bilibi_database::Error::Forbidden
            ))
        ),
    );
    let client = db.get().await?;
    let staff_role: i64 = client
        .query_one(
            "SELECT id FROM roles WHERE tenant_id=$1 AND is_system AND code=$2",
            &[&CUSTOMER, &bilibi_authz::STAFF_ROLE],
        )
        .await?
        .get(0);
    let staff_hash = bilibi_user::hash_password(password)?;
    let staff_identity: i64 = client
        .query_one(
            "INSERT INTO user_identities(kind,email,password_hash,last_tenant_id) VALUES('staff','staff.only@customer.example.test',$1,$2) RETURNING id",
            &[&staff_hash, &CUSTOMER],
        )
        .await?
        .get(0);
    let staff_person: i64 = client
        .query_one(
            "INSERT INTO persons(tenant_id,code,name,kind,email) VALUES($1,'staff_only','Staff Only','human','staff.only@customer.example.test') RETURNING id",
            &[&CUSTOMER],
        )
        .await?
        .get(0);
    let staff_user: i64 = client
        .query_one(
            "INSERT INTO users(tenant_id,identity_id,person_id,name) VALUES($1,$2,$3,'Staff Only') RETURNING id",
            &[&CUSTOMER, &staff_identity, &staff_person],
        )
        .await?
        .get(0);
    client
        .execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id) VALUES($1,$2,$3)",
            &[&CUSTOMER, &staff_user, &staff_role],
        )
        .await?;
    client
        .execute(
            "INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES($1,$2,100)",
            &[&CUSTOMER, &staff_person],
        )
        .await?;
    let staff_login = app
        .user
        .login(db, "staff.only@customer.example.test", password)
        .await?;
    let staff_scope = app.security.guard(db, &staff_login.token).await?;
    let staff_browser = Browser {
        app: &app,
        token: &staff_login.token,
    };
    let client = db.get().await?;
    let staff_has_company_update =
        bilibi_authz::holds_proof(&**client, &staff_scope, bilibi_company::UPDATE).await?;
    let staff_has_desk_manage =
        bilibi_authz::holds_proof(&**client, &staff_scope, bilibi_user::DESK_MANAGE).await?;
    checks.check(
        "a Staff-only account holds admin.company.update but not admin.user.desk.manage",
        staff_has_company_update && !staff_has_desk_manage,
    );
    let staff_remove = plans
        .commit(
            db,
            &staff_scope,
            &staff_browser,
            &[PlannedOperation {
                key: "core.user.desk.set".into(),
                input: json!({"company_id": 100, "person_id": manager_person, "assigned": false}),
            }],
        )
        .await;
    let staff_assign = users
        .set_desk(db, &staff_scope, 100, manager_person, true)
        .await;
    let desk_kept: bool = db
        .get()
        .await?
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM user_desks WHERE tenant_id=$1 AND person_id=$2 AND company_id=100)",
            &[&CUSTOMER, &manager_person],
        )
        .await?
        .get(0);
    checks.check(
        "a Staff-only account cannot change desks through core.user.desk.set",
        plan_forbidden(&staff_remove)
            && matches!(staff_assign, Err(bilibi_database::Error::Forbidden))
            && desk_kept,
    );

    let fixture = first_owner::Fixture {
        plans: &plans,
        registry: &registry,
        authentication: &authentication,
        users: &users,
        operator: &operator,
        browser: &browser,
    };
    first_owner::check(db, &mut checks, &fixture).await?;
    operator_join::check(db, &mut checks, &fixture).await?;

    println!("== 6. tenant 2's audit trail names the operator and the operator tenant");
    let audit = db
        .get()
        .await?
        .query(
            "SELECT auditable_type, count(*) FROM base_audit_mutations WHERE tenant_id=$1 AND actor_type='user' AND actor_id=$2 AND actor_tenant_id=1 GROUP BY 1 ORDER BY 1",
            &[&CUSTOMER, &operator.user()],
        )
        .await?;
    let kinds: Vec<(String, i64)> = audit.iter().map(|row| (row.get(0), row.get(1))).collect();
    println!("  {kinds:?}");
    for kind in [
        "company",
        "user.desk",
        "user.invitation",
        "authz.principal_role",
    ] {
        checks.check(
            &format!("{kind} changes are attributed to the operator of tenant 1"),
            kinds.iter().any(|(recorded, _)| recorded == kind),
        );
    }
    let stray: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM base_audit_mutations WHERE tenant_id<>$1 AND auditable_type='company' AND auditable_id='100'",
            &[&CUSTOMER],
        )
        .await?
        .get(0);
    checks.check(
        "company 100's change is recorded in no other tenant's ledger",
        stray == 0,
    );

    let value: Value = json!({"failed": checks.failed});
    if checks.failed.is_empty() {
        println!("== every check passed");
        Ok(())
    } else {
        println!("== {value}");
        Err(format!("{} check(s) failed", checks.failed.len()).into())
    }
}
