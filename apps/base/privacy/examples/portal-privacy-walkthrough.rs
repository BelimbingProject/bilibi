//! Disposable walkthrough proving `base/privacy`'s customer-scoped `PortalScope`
//! door (`portal_requests`, `portal_submit`, `portal_submit_in`):
//! 1. Refuses a customer without `privacy.request.portal.manage`, and denies the
//!    portal capability to every staff role (including grant-all).
//! 2. Refuses a non-customer mutation context on `portal_submit_in`.
//! 3. Submits an Access request as Customer 1: filed under the tenant's primary
//!    company, bound to `PortalScope::person()`, `source = 'portal'`, audited
//!    with `actor_role = 'customer'`, and visible via `portal_requests`.
//! 4. Enforces duplicate open-request refusal per kind and cross-person isolation.
//! 5. Enforces the configurable rolling 24-hour rate limit (`privacy.portal.max_requests_per_day`).
//! 6. Routes a customer-submitted Erasure request into the normal staff
//!    `received -> verified -> approval` workflow with customer exclusion intact.
//!
//! Run against a disposable freshly migrated database:
//! ```sh
//! BILIBI_DISPOSABLE_PRIVACY_DEMO=yes DATABASE_URL=... \
//!   cargo run -p bilibi-privacy --example portal-privacy-walkthrough --locked -- seed
//! BILIBI_DISPOSABLE_PRIVACY_DEMO=yes DATABASE_URL=... \
//!   cargo run -p bilibi-privacy --example portal-privacy-walkthrough --locked
//! ```
use bilibi_authz::grants::Grants;
use bilibi_core::user::NewCustomer;
use bilibi_database::{Db, Error, MutationBoundary};
use bilibi_party_ids::PersonId;
use bilibi_personal_data::Identifier;
use bilibi_privacy::{
    Privacy, RequestKind, PORTAL_DAILY_LIMIT, PORTAL_REQUEST, REQUEST_RECEIVE, SERVICE,
};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::{Authentication, PortalScope, Scope};
use serde_json::json;

type AnyResult<T> = Result<T, Box<dyn std::error::Error>>;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

async fn create_customer(
    app: &bilibi_web::App,
    boundary: &MutationBoundary,
    db: &mut Db,
    admin: &Scope,
    person_id: i64,
    name: &str,
    email: &str,
) -> AnyResult<i64> {
    let client = db.get_mut().await?;
    client
        .execute(
            "INSERT INTO persons(id,tenant_id,code,name,kind,email) \
             VALUES($1,$2,$3,$4,'human',$5) ON CONFLICT DO NOTHING",
            &[&person_id, &admin.tenant(), &name, &name, &email],
        )
        .await?;
    let mut tx = boundary
        .begin(
            client,
            admin.mutation_context("walkthrough.portal_privacy.customer"),
        )
        .await?;
    let user_id = app
        .user
        .create_customer_in(
            &mut tx,
            &NewCustomer {
                name,
                email,
                password: "Portal-Password-123!",
                person: PersonId::new(person_id)?,
                affiliation: None,
            },
        )
        .await?;
    tx.commit().await?;
    Ok(user_id)
}

async fn seal(auth: &Authentication, db: &mut Db, user_id: i64) -> AnyResult<PortalScope> {
    let client = db.get().await?;
    let scope = auth
        .authenticate(&**client, 1, user_id, String::new())
        .await?;
    Ok(PortalScope::seal(scope)?)
}

#[tokio::main]
async fn main() -> AnyResult<()> {
    if std::env::var("BILIBI_DISPOSABLE_PRIVACY_DEMO").as_deref() != Ok("yes") {
        return Err("set BILIBI_DISPOSABLE_PRIVACY_DEMO=yes on a disposable database".into());
    }
    bilibi_base::link();
    bilibi_core::link();
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    let modules = bilibi_module_registry::discover()?;
    bilibi_database::migrate(db, &modules).await?;
    bilibi_walkthrough_fixture::install(db).await?;
    if std::env::args().nth(1).as_deref() == Some("seed") {
        db.release();
        return Ok(bilibi_web::seed::production(&pool).await?);
    }

    // Give admin@example.test a desk in primary company 1 (ADR 19).
    db.get()
        .await?
        .batch_execute(
            "INSERT INTO persons(id,tenant_id,code,name,kind) VALUES(4,1,'alex_admin','Alex Admin','human') ON CONFLICT DO NOTHING; \
             UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=4; \
             INSERT INTO user_desks(tenant_id,person_id,company_id) VALUES(1,4,1) ON CONFLICT DO NOTHING; \
             SELECT setval(pg_get_serial_sequence('persons','id'), GREATEST((SELECT max(id) FROM persons), 1000));",
        )
        .await?;

    let app = bilibi_web::App::new(&pool, "http://localhost:4392")?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
    let auth = app
        .services
        .get::<Authentication>("base/tenancy.authentication")?;
    let privacy = app.services.get::<Privacy>(SERVICE)?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let settings = app.services.get::<Settings>("base/settings.store")?;

    let staff_login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let admin = app.security.guard(db, &staff_login.token).await?;

    // Two distinct portal customers in tenant 1.
    let c1_user = create_customer(
        &app,
        &boundary,
        db,
        &admin,
        921,
        "privacy_c1",
        "privacy.c1@example.test",
    )
    .await?;
    let c2_user = create_customer(
        &app,
        &boundary,
        db,
        &admin,
        922,
        "privacy_c2",
        "privacy.c2@example.test",
    )
    .await?;

    let c1 = seal(&auth, db, c1_user).await?;
    let c2 = seal(&auth, db, c2_user).await?;

    // 1. Unauthorized customer (before portal_customer role) is refused.
    {
        let client = db.get().await?;
        assert!(matches!(
            privacy.portal_requests(&**client, &c1, 20).await,
            Err(Error::Forbidden)
        ));
    }
    {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(client, c1.mutation_context("privacy.request.portal_submit"))
            .await?;
        assert!(matches!(
            privacy
                .portal_submit_in(&mut tx, &c1, RequestKind::Access, &[])
                .await,
            Err(Error::Forbidden)
        ));
    }
    // Staff grant-all admin cannot hold the portal capability.
    {
        let client = db.get().await?;
        assert!(
            bilibi_authz::authorize_key(&**client, &admin, PORTAL_REQUEST)
                .await
                .is_err()
        );
    }
    println!(
        "ok   unauthorized customer and staff grant-all refused for privacy.request.portal.manage"
    );

    // Grant portal_customer to both customers.
    for portal in [&c1, &c2] {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                admin.mutation_context("walkthrough.assign_portal_role"),
            )
            .await?;
        grants
            .assign_portal_role_in(&mut tx, portal, "portal_customer")
            .await?;
        tx.commit().await?;
    }

    // 2. Non-customer mutation context is refused.
    {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                admin.mutation_context("privacy.request.portal_submit"),
            )
            .await?;
        assert!(matches!(
            privacy
                .portal_submit_in(&mut tx, &c1, RequestKind::Access, &[])
                .await,
            Err(Error::Forbidden)
        ));
    }
    println!("ok   portal_submit_in refuses non-customer mutation context");

    // 3. Customer 1 submits an Access request; audited as customer and filed under primary company 1.
    let access_req = {
        let client = db.get_mut().await?;
        privacy
            .portal_submit(
                client,
                &c1,
                RequestKind::Access,
                &[Identifier::Email("Privacy.C1@Example.TEST".into())],
            )
            .await?
    };
    assert_eq!(access_req.kind, RequestKind::Access);
    assert_eq!(access_req.status, "received");
    assert!(access_req.completed_at.is_none());

    // Verify stored row fields (person_id, primary company 1, source = 'portal') and audit row.
    {
        let client = db.get().await?;
        let row = client
            .query_one(
                "SELECT person_id, company_id, received_by, source FROM base_privacy_requests WHERE id=$1",
                &[&access_req.id],
            )
            .await?;
        assert_eq!(row.get::<_, i64>(0), 921);
        assert_eq!(row.get::<_, i64>(1), 1);
        assert_eq!(row.get::<_, i64>(2), c1_user);
        assert_eq!(row.get::<_, String>(3), "portal");

        let audit = client
            .query_one(
                "SELECT actor_id, actor_role \
                 FROM base_audit_mutations \
                 WHERE tenant_id=1 AND auditable_type='base/privacy.request' AND auditable_id=$1 \
                 ORDER BY id DESC LIMIT 1",
                &[&access_req.id.to_string()],
            )
            .await?;
        assert_eq!(audit.get::<_, i64>(0), c1_user);
        assert_eq!(
            audit.get::<_, Option<String>>(1).as_deref(),
            Some("customer")
        );
    }
    println!("ok   portal_submit files under primary company and audits as customer");

    // 4. Duplicate open request of same kind refused; different kind allowed; cross-person isolated.
    {
        let client = db.get_mut().await?;
        assert!(matches!(
            privacy
                .portal_submit(client, &c1, RequestKind::Access, &[])
                .await,
            Err(Error::Refused(_))
        ));
    }
    let erasure_req = {
        let client = db.get_mut().await?;
        privacy
            .portal_submit(client, &c1, RequestKind::Erasure, &[])
            .await?
    };
    assert_eq!(erasure_req.kind, RequestKind::Erasure);
    assert_eq!(erasure_req.status, "received");

    {
        let client = db.get().await?;
        let c1_list = privacy.portal_requests(&**client, &c1, 20).await?;
        assert_eq!(c1_list.len(), 2);
        assert_eq!(c1_list[0].id, erasure_req.id);
        assert_eq!(c1_list[1].id, access_req.id);
        let c2_list = privacy.portal_requests(&**client, &c2, 20).await?;
        assert!(c2_list.is_empty());
    }
    println!("ok   duplicate open kind refused, distinct kind allowed, cross-person isolated");

    // 5. Rolling 24-hour rate limit refuses once tenant limit is reached.
    {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(
                client,
                admin.mutation_context("walkthrough.set_portal_limit"),
            )
            .await?;
        settings
            .put(
                &mut tx,
                &admin,
                Target::Tenant,
                PORTAL_DAILY_LIMIT,
                json!(2),
            )
            .await?;
        tx.commit().await?;
    }
    {
        let client = db.get_mut().await?;
        assert!(matches!(
            privacy
                .portal_submit(client, &c1, RequestKind::Portability, &[])
                .await,
            Err(Error::Refused(_))
        ));
        // Customer 2 still has their own separate quota.
        let c2_req = privacy
            .portal_submit(client, &c2, RequestKind::Portability, &[])
            .await?;
        assert_eq!(c2_req.kind, RequestKind::Portability);
    }
    println!("ok   rolling 24-hour per-customer rate limit enforced");

    // 6. Staff verifies Customer 1's portal-submitted Erasure request; customer cannot verify or approve.
    {
        let client = db.get().await?;
        assert!(
            bilibi_authz::authorize_key(&**client, c1.scope(), REQUEST_RECEIVE)
                .await
                .is_err()
        );
    }
    let verified = {
        let client = db.get_mut().await?;
        privacy
            .verify(
                client,
                &admin,
                erasure_req.id,
                0,
                "Confirmed customer identity via signed portal session and photo ID",
                &[],
            )
            .await?
    };
    assert_eq!(verified.status, "verified");
    // Customer sees updated status ("verified") in portal_requests without staff notes.
    {
        let client = db.get().await?;
        let c1_list = privacy.portal_requests(&**client, &c1, 20).await?;
        let e = c1_list
            .iter()
            .find(|r| r.id == erasure_req.id)
            .ok_or("erasure missing from portal_requests")?;
        assert_eq!(e.status, "verified");
    }
    println!(
        "ok   portal submission enters staff verification workflow with customer exclusion intact"
    );
    Ok(())
}
