//! Disposable walkthrough and live server for issue #1040: staff giving and
//! removing an extra contributed all-portal role on one customer account, both
//! through the facade/UI contracts and through AI Connect operations.
//!
//! Run automated walkthrough:
//! ```sh
//! BILIBI_PORTAL_ROLES_DEMO=disposable DATABASE_URL=... \
//!   cargo run -p bilibi-web --example portal-roles-walkthrough --locked
//! ```
//! Or run a live server for browser proof:
//! ```sh
//! BILIBI_PORTAL_ROLES_DEMO=disposable DATABASE_URL=... APP_ORIGIN=https://... \
//!   cargo run -p bilibi-web --example portal-roles-walkthrough --locked -- --serve 127.0.0.1:4380
//! ```
use bilibi_agent_api::page::{Call, PageContracts};
use bilibi_authz::{
    grants::Grants, CapabilityDefinition, RoleDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_database::{Db, Error, MutationBoundary};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_person::PersonId;
use bilibi_portal::{PortalService, PORTAL_ACCOUNT, PORTAL_ROLE, SERVICE as PORTAL_SERVICE};
use bilibi_tenancy::{Authentication, PortalScope, Scope};
use bilibi_user::NewCustomer;
use serde_json::json;

type AnyResult<T> = Result<T, Box<dyn std::error::Error>>;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

const EXTRA_CAP: &str = "portal.cases.company.view";
const EXTRA_ROLE: &str = "portal_company_cases";

inventory::submit! { Contribution::new(
    VOCABULARY,
    "portal-roles-walkthrough.vocabulary",
    Provenance { module: "core/portal", source: file!(), line: line!() },
    &VocabularyContribution {
        domains: &["portal"],
        verbs: &["view"],
        capabilities: &[CapabilityDefinition::portal(EXTRA_CAP)],
        roles: &[RoleDefinition {
            code: EXTRA_ROLE,
            name: "Company cases viewer",
            description: "Read colleagues' portal cases for your company",
            grant_all: false,
            capabilities: &[EXTRA_CAP],
        }],
        system_principals: &[],
    },
) }

async fn setup_fixture(
    app: &bilibi_web::App,
    db: &mut Db,
) -> AnyResult<(Scope, String, Scope, i64, PortalScope)> {
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let auth = app
        .services
        .get::<Authentication>("base/tenancy.authentication")?;

    // Give admin@example.test a desk and ensure tenant 1 timezone is non-UTC for UI proof.
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO persons(id,tenant_id,code,name,kind) VALUES(4,1,'alex_admin','Alex Admin','human') ON CONFLICT DO NOTHING; \
             UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=4; \
             INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES(1,4,1) ON CONFLICT DO NOTHING; \
             INSERT INTO persons(id,tenant_id,code,name,kind,email) VALUES(940,1,'portal_role_customer','Siti Portal Customer','human','siti.roles@example.test') ON CONFLICT DO NOTHING; \
             SELECT setval(pg_get_serial_sequence('persons','id'), GREATEST((SELECT max(id) FROM persons), 1000));",
        )
        .await?;

    let admin_login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let admin = app.security.guard(db, &admin_login.token).await?;

    let viewer_login = app
        .user
        .login(
            db,
            "viewer@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let viewer = app.security.guard(db, &viewer_login.token).await?;

    // Create customer account and grant base portal_customer role.
    let customer_user = {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                admin.mutation_context("walkthrough.create_customer"),
            )
            .await?;
        let user_id = app
            .user
            .create_customer_in(
                &mut tx,
                &NewCustomer {
                    name: "Siti Portal Customer",
                    email: "siti.roles@example.test",
                    password: "Portal-Password-123!",
                    person: PersonId::new(940)?,
                    affiliation: None,
                },
            )
            .await?;
        tx.commit().await?;
        user_id
    };
    let portal = {
        let client = db.get().await?;
        PortalScope::seal(
            auth.authenticate(&**client, 1, customer_user, String::new())
                .await?,
        )?
    };
    {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                admin.mutation_context("walkthrough.base_portal_role"),
            )
            .await?;
        grants
            .assign_portal_role_in(&mut tx, &portal, PORTAL_ROLE)
            .await?;
        tx.commit().await?;
    }
    Ok((admin, admin_login.token, viewer, customer_user, portal))
}

#[tokio::main]
async fn main() -> AnyResult<()> {
    if std::env::var("BILIBI_PORTAL_ROLES_DEMO").as_deref() != Ok("disposable") {
        return Err("set BILIBI_PORTAL_ROLES_DEMO=disposable on a disposable database".into());
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;

    let origin = std::env::var("APP_ORIGIN").unwrap_or_else(|_| "http://127.0.0.1:4380".into());
    let app = bilibi_web::App::new(&pool, &origin)?;
    let (admin, admin_token, viewer, customer_user, portal) = setup_fixture(&app, db).await?;

    // Optional live server mode for Chromium proof.
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--serve") {
        let bind = args.next().unwrap_or_else(|| "127.0.0.1:4380".into());
        // Set tenant company 1 timezone to Asia/Kuala_Lumpur so non-UTC top bar is proven.
        db.get()
            .await?
            .execute(
                "INSERT INTO base_settings(key,tenant_id,scope_type,scope_id,value,is_encrypted) \
                 VALUES('datetime.timezone',1,'company',1,'\"Asia/Kuala_Lumpur\"'::jsonb,false) \
                 ON CONFLICT (key,tenant_id,scope_type,scope_id) DO UPDATE SET value=EXCLUDED.value",
                &[],
            )
            .await?;
        db.release();
        let router = bilibi_web::staff_router(app);
        let listener = tokio::net::TcpListener::bind(&bind).await?;
        println!("READY {bind}");
        axum::serve(listener, router).await?;
        return Ok(());
    }

    let grants = app.services.get::<Grants>("base/authz.grants")?;
    let access = app.services.get::<PortalService>(PORTAL_SERVICE)?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let contracts = app
        .services
        .get::<PageContracts>(bilibi_agent_api::page::SERVICE)?;

    // 1. Authz discovers reconciled contributed all-portal roles and excludes staff/grant-all roles.
    let all_roles = {
        let client = db.get().await?;
        assert!(grants
            .portal_roles(&**client, portal.scope())
            .await
            .is_err());
        grants.portal_roles(&**client, &admin).await?
    };
    assert!(all_roles.iter().any(|r| r.code == PORTAL_ROLE));
    assert!(all_roles.iter().any(|r| r.code == EXTRA_ROLE));
    assert!(!all_roles.iter().any(|r| r.code == "core_admin"));
    assert!(!all_roles.iter().any(|r| r.code == "tenant_owner"));
    println!("ok   Grants::portal_roles returns only reconciled contributed all-portal non-grant-all roles");

    // 2. Authz enforces audience rules on Grants::set_customer_portal_role_in.
    {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                admin.mutation_context("walkthrough.refuse_staff_target"),
            )
            .await?;
        assert!(matches!(
            grants
                .set_customer_portal_role_in(&mut tx, &admin, viewer.user(), EXTRA_ROLE, true)
                .await,
            Err(Error::NotFound)
        ));
        assert!(matches!(
            grants
                .set_customer_portal_role_in(&mut tx, &admin, customer_user, "core_admin", true)
                .await,
            Err(Error::Invalid)
        ));
        assert!(matches!(
            grants
                .set_customer_portal_role_in(&mut tx, &admin, customer_user, "tenant_owner", true)
                .await,
            Err(Error::Invalid)
        ));
    }
    {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                portal.mutation_context("walkthrough.refuse_customer_actor"),
            )
            .await?;
        assert!(grants
            .set_customer_portal_role_in(&mut tx, portal.scope(), customer_user, EXTRA_ROLE, true)
            .await
            .is_err());
    }
    println!("ok   Grants::set_customer_portal_role_in enforces audience rules");

    // 3. PortalService refuses unauthorized staff and refuses stripping portal_customer.
    {
        let client = db.get().await?;
        assert!(matches!(
            access
                .preview_account_role(&**client, &viewer, customer_user, EXTRA_ROLE, true)
                .await,
            Err(Error::Forbidden)
        ));
        assert!(access
            .preview_account_role(&**client, &admin, customer_user, PORTAL_ROLE, false)
            .await?
            .is_err());
        assert!(
            bilibi_authz::authorize_portal(&**client, &portal, EXTRA_CAP)
                .await
                .is_err()
        );
    }
    println!("ok   PortalService refuses unauthorized staff and portal_customer removal");

    // 4. AI Connect read contracts list extra portal roles and customer account roles.
    let roles_read = contracts
        .read(db, &admin, "core.portal.role.list", &json!({}))
        .await?;
    let role_items = roles_read["result"]["items"]
        .as_array()
        .ok_or_else(|| format!("missing items in core.portal.role.list: {roles_read}"))?;
    assert!(role_items
        .iter()
        .any(|item| item["code"].as_str() == Some(EXTRA_ROLE)));

    // 5. Staff grants extra portal role through the shared contract (AI parity + UI contract).
    let grant_out = contracts
        .submit(
            db,
            &Call {
                service: "core/portal.pages",
                event: "grant_portal_role",
                contract: "core.portal.account.role.grant",
                scope: &admin,
                credential: &admin_token,
            },
            json!({"id": customer_user, "role": EXTRA_ROLE}),
        )
        .await?;
    let granted_roles = grant_out["result"]["roles"]
        .as_array()
        .or_else(|| grant_out["roles"].as_array())
        .ok_or_else(|| format!("missing roles in grant output: {grant_out}"))?;
    assert!(granted_roles.iter().any(|v| v.as_str() == Some(EXTRA_ROLE)));

    // core.portal.account.list includes the newly assigned extra portal role.
    let accounts_read = contracts
        .read(db, &admin, "core.portal.account.list", &json!({}))
        .await?;
    let listed = accounts_read["result"]
        .as_array()
        .ok_or_else(|| format!("missing result in account.list: {accounts_read}"))?
        .iter()
        .find(|row| row["id"].as_i64() == Some(customer_user))
        .ok_or("customer missing from core.portal.account.list")?;
    assert!(listed["roles"]
        .as_array()
        .is_some_and(|r| r.iter().any(|v| v.as_str() == Some(EXTRA_ROLE))));

    // Customer now holds the extra portal capability and write is audited as staff.
    {
        let client = db.get().await?;
        bilibi_authz::authorize_portal(&**client, &portal, EXTRA_CAP).await?;
        let audit = client
            .query_one(
                "SELECT actor_id, actor_role FROM base_audit_mutations \
                 WHERE tenant_id=1 AND auditable_type='authz.principal_role' \
                 ORDER BY id DESC LIMIT 1",
                &[],
            )
            .await?;
        assert_eq!(audit.get::<_, i64>(0), admin.user());
        assert!(audit.get::<_, Option<String>>(1).is_none());
    }
    println!(
        "ok   extra portal role granted via contract, listed in AI Connect, authorized on customer, audited as staff"
    );

    // 6. Staff removes extra portal role through the shared contract.
    let revoke_out = contracts
        .submit(
            db,
            &Call {
                service: "core/portal.pages",
                event: "revoke_portal_role",
                contract: "core.portal.account.role.revoke",
                scope: &admin,
                credential: &admin_token,
            },
            json!({"id": customer_user, "role": EXTRA_ROLE}),
        )
        .await?;
    let remaining_roles = revoke_out["result"]["roles"]
        .as_array()
        .or_else(|| revoke_out["roles"].as_array())
        .ok_or_else(|| format!("missing roles in revoke output: {revoke_out}"))?;
    assert!(!remaining_roles
        .iter()
        .any(|v| v.as_str() == Some(EXTRA_ROLE)));
    assert!(remaining_roles
        .iter()
        .any(|v| v.as_str() == Some(PORTAL_ROLE)));

    // Customer loses the extra capability while keeping base portal access.
    {
        let client = db.get().await?;
        assert!(
            bilibi_authz::authorize_portal(&**client, &portal, EXTRA_CAP)
                .await
                .is_err()
        );
        bilibi_authz::authorize_portal(&**client, &portal, PORTAL_ACCOUNT).await?;
    }
    println!("ok   extra portal role removed via contract; customer loses extra key and keeps base portal access");

    // 7. Unreconciled extra portal roles are omitted from list and refused with field errors by preview and commit.
    {
        let client = db.get_mut().await?;
        client
            .execute(
                "DELETE FROM role_capabilities WHERE tenant_id=1 AND role_id IN (SELECT id FROM roles WHERE tenant_id=1 AND code=$1)",
                &[&EXTRA_ROLE],
            )
            .await?;
        client
            .execute(
                "DELETE FROM roles WHERE tenant_id=1 AND code=$1",
                &[&EXTRA_ROLE],
            )
            .await?;
        assert!(!grants
            .portal_roles(&**client, &admin)
            .await?
            .iter()
            .any(|r| r.code == EXTRA_ROLE));
        assert!(!access
            .portal_roles(&**client, &admin)
            .await?
            .iter()
            .any(|r| r.code == EXTRA_ROLE));
        assert!(access
            .preview_account_role(&**client, &admin, customer_user, EXTRA_ROLE, true)
            .await?
            .is_err());
        let mut tx = boundary
            .begin(
                client,
                admin.mutation_context("walkthrough.unreconciled_role"),
            )
            .await?;
        assert!(access
            .set_account_role_in(&mut tx, &admin, customer_user, EXTRA_ROLE, true)
            .await?
            .is_err());
    }
    println!("ok   unreconciled extra portal role is omitted from list and refused with field errors by preview and commit");
    Ok(())
}
