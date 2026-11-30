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
use bilibi_database::pool;
use bilibi_tenancy::{Authentication, ProofFuture, Scope};
use serde_json::{json, Value};
use tokio_postgres::Transaction;
bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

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
    let db = pool(&std::env::var("DATABASE_URL")?)?;
    bilibi_database::migrate(&db, &bilibi_module_registry::discover()?).await?;
    bilibi_walkthrough_fixture::install(&db).await?;
    db.get()
        .await?
        .batch_execute(
            "DELETE FROM platform_operator; INSERT INTO platform_operator(singleton,tenant_id) VALUES(true,1)",
        )
        .await?;
    let app = bilibi_web::App::new(db.clone(), "http://localhost:35574")?;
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
    let login = app.user.login("admin@example.test", password).await?;
    let operator = app.security.guard(&login.token).await?;
    let browser = Browser {
        app: &app,
        token: &login.token,
    };
    let seal = |scope: Scope, tenant: i64| {
        let db = db.clone();
        let authentication = authentication.clone();
        async move {
            let client = db.get().await?;
            authentication
                .for_tenant_setup(&**client, &scope, tenant)
                .await
        }
    };

    println!("== 1. the operator seals tenant {CUSTOMER}'s setup without a membership there");
    let setup = seal(operator.clone(), CUSTOMER).await?;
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
    let own = seal(operator.clone(), 1).await;
    checks.check(
        "the operator's own tenant is refused (Invalid)",
        matches!(own, Err(bilibi_database::Error::Invalid)),
    );
    let unknown = seal(operator.clone(), 999_999).await;
    checks.check(
        "an unknown tenant is refused (NotFound)",
        matches!(unknown, Err(bilibi_database::Error::NotFound)),
    );
    let member_login = app
        .user
        .login("manager@other.example.test", password)
        .await?;
    let member = app.security.guard(&member_login.token).await?;
    let not_operator = seal(member, 1).await;
    checks.check(
        "a tenant 2 administrator, not the operator, cannot seal one (Forbidden)",
        matches!(not_operator, Err(bilibi_database::Error::Forbidden)),
    );

    println!("== 2. setup reads are admitted, business reads are refused");
    let listed = registry
        .read(&db, &setup, "core.company.list", &json!({}))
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
        let refused = registry.read(&db, &setup, business, &json!({})).await;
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
        .read(&db, &setup, "core.user.pins.read", &json!({}))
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
        .read(&db, &setup, "core.company.list", &json!({}))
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
        .read(
            &db,
            &setup,
            "core.company.get",
            &json!({"company_id":trade}),
        )
        .await;
    checks.check(
        "core.company.get refuses the trade organisation",
        forbidden(&get),
    );
    let own = registry
        .read(&db, &setup, "core.company.get", &json!({"company_id":100}))
        .await;
    checks.check(
        "core.company.get reads the tenant's own company",
        own.is_ok(),
    );
    let relationships = registry
        .read(
            &db,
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
            "SELECT id FROM roles WHERE tenant_id=$1 AND name='manager' AND code IS NULL",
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
                &setup,
                &bilibi_user::InvitationInput {
                    name: name.into(),
                    email: email.into(),
                    roles: vec![role],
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
            &setup,
            &bilibi_user::InvitationInput {
                name: "Alex Admin".into(),
                email: "admin@example.test".into(),
                roles: Vec::new(),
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
            &setup,
            &authority,
            &[PlannedOperation {
                key: "core.user.invitation.create".into(),
                input: json!({"name":"Siti Rahman","email":"siti.rahman@customer.example.test","role_ids":[role]}),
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
    checks.check("the plan assigns the custom manager role by ID", assigned);
    let open = registry
        .read(&db, &setup, "core.user.invitation.list", &json!({}))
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
            &setup,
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
        .read(&db, &setup, "base.settings_editor.tenant.list", &json!({}))
        .await?;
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
    for kind in ["company", "user.invitation", "authz.principal_role"] {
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
