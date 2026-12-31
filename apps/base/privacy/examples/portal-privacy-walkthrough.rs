//! Disposable walkthrough proving `base/privacy`'s customer-scoped `PortalScope`
//! door (`portal_requests`, `portal_submit`, `portal_submit_in`):
//! 1. Refuses a customer without `privacy.request.portal.manage`, and denies the
//!    portal capability to every staff role (including grant-all).
//! 2. Refuses a non-customer mutation context on `portal_submit_in`.
//! 3. Submits an Access request as Customer 1: filed under the tenant's primary
//!    company, bound to `PortalScope::person()`, `source = 'portal'`, audited
//!    with `actor_role = 'customer'`, and visible via `portal_requests`.
//! 4. Enforces duplicate open-request refusal per kind and cross-person isolation.
//!    A person kept as three merged contacts, two with their own sign-in, has
//!    one list, one open request per kind and one rolling 24-hour limit;
//!    another customer, and tenant 2 where the same IDs are merged differently,
//!    stay apart.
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
use bilibi_party_ids::{OrganisationId, PersonId};
use bilibi_privacy::{
    NewRequest, Privacy, RequestKind, PORTAL_DAILY_LIMIT, PORTAL_REQUEST, SERVICE, STEP_UP_ERASURE,
};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::{PortalScope, Scope};
use serde_json::json;
use std::time::Duration;

#[path = "support/authenticator.rs"]
mod authenticator;
#[path = "support/erasure.rs"]
pub mod erasure_approval;

type AnyResult<T> = Result<T, Box<dyn std::error::Error>>;
const PORTAL_PASSWORD: &str = "Portal-Password-123!";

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
                password: PORTAL_PASSWORD,
                person: PersonId::new(person_id)?,
                affiliation: None,
            },
        )
        .await?;
    tx.commit().await?;
    Ok(user_id)
}

async fn sign_in(
    app: &bilibi_web::App,
    db: &mut Db,
    tenant: i64,
    email: &str,
) -> AnyResult<(bilibi_core::user::Login, PortalScope)> {
    let login = app
        .user
        .portal_login(db, tenant, email, PORTAL_PASSWORD)
        .await?;
    assert!(!login.pending);
    let scope = app
        .security
        .sessions
        .check_portal(&**db.get().await?, &login.token)
        .await?;
    Ok((login, PortalScope::seal(scope)?))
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
             INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,4,1),(1,6,1) ON CONFLICT DO NOTHING; \
             SELECT setval(pg_get_serial_sequence('persons','id'), GREATEST((SELECT max(id) FROM persons), 1000));",
        )
        .await?;

    let app = bilibi_web::App::new(&pool, "http://localhost:4392")?;
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    grants.reconcile(db).await?;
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

    let (_, c1) = sign_in(&app, db, admin.tenant(), "privacy.c1@example.test").await?;
    let (c2_login, c2) = sign_in(&app, db, admin.tenant(), "privacy.c2@example.test").await?;
    assert_eq!(c1.scope().user(), c1_user);
    assert_eq!(c2.scope().user(), c2_user);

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
                .portal_submit_in(&mut tx, &c1, RequestKind::Access)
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
                .portal_submit_in(&mut tx, &c1, RequestKind::Access)
                .await,
            Err(Error::Forbidden)
        ));
    }
    println!("ok   portal_submit_in refuses non-customer mutation context");

    // 3. Customer 1 submits an Access request; audited as customer and filed under primary company 1.
    let access_req = {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(client, c1.mutation_context("privacy.request.portal_submit"))
            .await?;
        let request = privacy
            .portal_submit_in(&mut tx, &c1, RequestKind::Access)
            .await?;
        assert!(matches!(
            privacy
                .portal_submit_in(&mut tx, &c1, RequestKind::Access)
                .await,
            Err(Error::Refused(_))
        ));
        let observer = bilibi_walkthrough_fixture::checking().await?;
        let locked = observer
            .query_one(
                "SELECT id FROM users WHERE tenant_id=$1 AND id=$2 FOR UPDATE NOWAIT",
                &[&admin.tenant(), &c1_user],
            )
            .await
            .expect_err("submission must hold the customer's account row");
        assert_eq!(
            locked.code(),
            Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE)
        );
        tx.commit().await?;
        request
    };
    assert_eq!(access_req.kind, RequestKind::Access);
    assert_eq!(access_req.status, "received");
    assert!(access_req.completed_at.is_none());

    // Verify stored row fields (person_id, primary company 1, source = 'portal') and audit row.
    {
        let client = db.get().await?;
        let row = client
            .query_one(
                "SELECT person_id, company_id, received_by, source, identifiers FROM base_privacy_requests WHERE tenant_id=1 AND id=$1",
                &[&access_req.id],
            )
            .await?;
        assert_eq!(row.get::<_, i64>(0), 921);
        assert_eq!(row.get::<_, i64>(1), 1);
        assert_eq!(row.get::<_, i64>(2), c1_user);
        assert_eq!(row.get::<_, String>(3), "portal");
        assert_eq!(row.get::<_, serde_json::Value>(4), json!([]));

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
    let erasure_req = {
        let client = db.get_mut().await?;
        privacy
            .portal_submit(client, &c1, RequestKind::Erasure)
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

    let own = [erasure_req.id, access_req.id];
    check_merged_contacts(db, &app, &boundary, &admin, &privacy, (&c1, &own), &c2).await?;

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
    let erasure_req = {
        let client = db.get_mut().await?;
        for id in [access_req.id, erasure_req.id] {
            privacy
                .refuse(client, &admin, id, 0, "Withdrawn by the person")
                .await?;
        }
        client
            .execute(
                "UPDATE base_privacy_requests SET received_at=clock_timestamp()-interval '25 hours' WHERE tenant_id=1 AND id=$1",
                &[&access_req.id],
            )
            .await?;
        client
            .execute(
                "UPDATE base_privacy_requests SET received_at=clock_timestamp()-interval '23 hours' WHERE tenant_id=1 AND id=$1",
                &[&erasure_req.id],
            )
            .await?;
        let mut tx = boundary
            .begin(client, c1.mutation_context("privacy.request.portal_submit"))
            .await?;
        let request = privacy
            .portal_submit_in(&mut tx, &c1, RequestKind::Erasure)
            .await?;
        assert!(matches!(
            privacy
                .portal_submit_in(&mut tx, &c1, RequestKind::Portability)
                .await,
            Err(Error::Refused(_))
        ));
        tx.commit().await?;
        let c2_req = privacy
            .portal_submit(client, &c2, RequestKind::Portability)
            .await?;
        assert_eq!(c2_req.kind, RequestKind::Portability);
        client
            .execute(
                "UPDATE users SET status='suspended' WHERE tenant_id=$1 AND id=7",
                &[&admin.tenant()],
            )
            .await?;
        client
            .execute(
                "UPDATE base_privacy_requests
                 SET status='verified', verified_by=7, verified_at=clock_timestamp(),
                     verification='Identity checked', due_at=clock_timestamp()+interval '1 day'
                 WHERE tenant_id=$1 AND id=$2",
                &[&admin.tenant(), &c2_req.id],
            )
            .await?;

        client
            .execute(
                "UPDATE base_privacy_requests SET received_at=clock_timestamp()-interval '92 days',refused_at=clock_timestamp()-interval '91 days' WHERE tenant_id=1 AND id=$1",
                &[&access_req.id],
            )
            .await?;
        client
            .execute(
                "UPDATE base_privacy_requests SET received_at=clock_timestamp()-interval '92 days',due_at=clock_timestamp()+interval '1 day' WHERE tenant_id=1 AND id=$1",
                &[&request.id],
            )
            .await?;
        let list = privacy.portal_requests(&**client, &c1, 20).await?;
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, request.id);
        assert_eq!(list[1].status, "refused");
        assert_eq!(
            privacy.portal_requests(&**client, &c1, 1).await?[0].id,
            request.id
        );
        request
    };
    println!("ok   rolling quota, transaction refusals, and open-first recent status");

    let admin_key = authenticator::enroll(db, &app, &admin).await?;
    check_due_notice(
        db,
        &app,
        &pool,
        &admin
            .clone()
            .presenting_step_up(&authenticator::code(&admin_key, 0)),
        erasure_req.id,
        c1_user,
    )
    .await?;

    app.user
        .portal_logout(db, &c2_login.token, &c2_login.csrf)
        .await?;
    {
        let client = db.get_mut().await?;
        assert!(matches!(
            privacy.portal_requests(&**client, &c2, 20).await,
            Err(Error::Unauthorized)
        ));
        assert!(matches!(
            privacy
                .portal_submit(client, &c2, RequestKind::Access)
                .await,
            Err(Error::Unauthorized)
        ));
    }

    let verified = {
        let client = db.get_mut().await?;
        let verify_as_customer = privacy
            .verify(
                client,
                c1.scope(),
                erasure_req.id,
                0,
                "Customer statement",
                &[],
            )
            .await;
        assert!(matches!(
            verify_as_customer,
            Err(Error::Forbidden | Error::NotFound)
        ));
        privacy
            .verify(
                client,
                &admin,
                erasure_req.id,
                0,
                "Confirmed customer identity",
                &[],
            )
            .await?
    };
    assert_eq!(verified.status, "verified");
    assert_eq!(
        privacy.portal_requests(&**db.get().await?, &c1, 1).await?[0].status,
        "verified"
    );

    let second_login = app
        .user
        .login(db, "ai@agent.my", bilibi_walkthrough_fixture::PASSWORD)
        .await?;
    let second = app.security.guard(db, &second_login.token).await?;
    erasure_approval::publish_rules(db, &app, &admin, 1).await?;
    let sent = privacy
        .submit_erasure(db.get_mut().await?, &admin, verified.id, verified.version)
        .await?;
    assert!(sent.approval_awaiting);
    assert!(erasure_approval::vote(db, &app, c1.scope(), &sent, true)
        .await
        .is_err());
    assert!(erasure_approval::vote(
        db,
        &app,
        &admin
            .clone()
            .presenting_step_up(&authenticator::code(&admin_key, 1)),
        &sent,
        true,
    )
    .await
    .is_err());
    assert!(matches!(
        erasure_approval::vote(db, &app, &second, &sent, true).await,
        Err(Error::StepUpRequired {
            operation: STEP_UP_ERASURE,
            ..
        })
    ));
    let second_key = authenticator::enroll(db, &app, &second).await?;
    erasure_approval::vote(
        db,
        &app,
        &second
            .clone()
            .presenting_step_up(&authenticator::code(&second_key, 0)),
        &sent,
        true,
    )
    .await?;
    let client = db.get().await?;
    let approved = privacy.request(&**client, &admin, sent.id).await?;
    assert_eq!(approved.status, "running");
    assert_eq!(approved.approved_by, Some(second.user()));
    println!(
        "ok   customers and verifiers cannot approve erasure, independent approval requires 2FA"
    );
    Ok(())
}

/// The IDs a customer's own list shows.
async fn listed(privacy: &Privacy, db: &mut Db, portal: &PortalScope) -> AnyResult<Vec<i64>> {
    let client = db.get().await?;
    Ok(privacy
        .portal_requests(&**client, portal, 20)
        .await?
        .iter()
        .map(|request| request.id)
        .collect())
}

/// Mei is three contacts: 923 survives, 924 has its own sign-in and 925 has
/// none. `other` (921, with the requests it must keep seeing) and `quiet` (922,
/// with none) are other people.
async fn check_merged_contacts(
    db: &mut Db,
    app: &bilibi_web::App,
    boundary: &MutationBoundary,
    admin: &Scope,
    privacy: &Privacy,
    (other, own): (&PortalScope, &[i64]),
    quiet: &PortalScope,
) -> AnyResult<()> {
    let grants = app.services.get::<Grants>("base/authz.grants")?;
    let mut portals = Vec::new();
    for (person, name, email) in [
        (923, "mei_wong", "mei.wong@example.test"),
        (924, "mei_wong_2", "mei.old@example.test"),
    ] {
        create_customer(app, boundary, db, admin, person, name, email).await?;
        let (_, portal) = sign_in(app, db, admin.tenant(), email).await?;
        let mut tx = boundary
            .begin(
                db.get_mut().await?,
                admin.mutation_context("walkthrough.assign_portal_role"),
            )
            .await?;
        grants
            .assign_portal_role_in(&mut tx, &portal, "portal_customer")
            .await?;
        tx.commit().await?;
        portals.push(portal);
    }
    let [mei, mei_old] = <[PortalScope; 2]>::try_from(portals).map_err(|_| "two sign-ins")?;

    // Before the merge: staff record one request on 925, and 924 submits one.
    let client = db.get_mut().await?;
    client
        .execute(
            "INSERT INTO persons(id,tenant_id,code,name,kind) VALUES(925,1,'m_wong','M. Wong','human')",
            &[],
        )
        .await?;
    let recorded = privacy
        .receive(
            client,
            admin,
            NewRequest {
                kind: RequestKind::Access,
                person: PersonId::new(925)?,
                identifiers: vec![],
                company: OrganisationId::new(1)?,
            },
        )
        .await?;
    let submitted = privacy
        .portal_submit(client, &mei_old, RequestKind::Erasure)
        .await?;
    // Tenant 2 has open requests on the same IDs, and merges 921 and 922 into
    // 923 there.
    client
        .batch_execute(
            "INSERT INTO base_privacy_requests(tenant_id,kind,person_id,company_id,received_by,due_at,source) \
             SELECT 2,'portability',person,1,1,clock_timestamp()+interval '9 days','portal' \
             FROM unnest(ARRAY[921,922,923,924,925]) AS person; \
             INSERT INTO base_records_redirects(tenant_id,kind,from_id,to_id) \
             VALUES(2,'person','921','923'),(2,'person','922','923')",
        )
        .await?;
    assert!(listed(privacy, db, &mei).await?.is_empty());
    assert_eq!(listed(privacy, db, &mei_old).await?, [submitted.id]);

    db.get_mut()
        .await?
        .batch_execute(
            "INSERT INTO base_records_redirects(tenant_id,kind,from_id,to_id) \
             VALUES(1,'person','924','923'),(1,'person','925','923')",
        )
        .await?;
    for portal in [&mei, &mei_old] {
        assert_eq!(
            listed(privacy, db, portal).await?,
            [submitted.id, recorded.id]
        );
        for kind in [RequestKind::Access, RequestKind::Erasure] {
            let refused = privacy
                .portal_submit(db.get_mut().await?, portal, kind)
                .await;
            assert!(matches!(refused, Err(Error::Refused(_))), "{refused:?}");
        }
    }
    println!("ok   merged contacts share one list and one open request per kind");

    // A kind nobody has open here is allowed, once, whoever of the two asks:
    // tenant 2's open portability requests do not count. The second sign-in
    // waits for the first one's transaction, then finds its request.
    let portability = {
        let mut waiting = bilibi_walkthrough_fixture::checking().await?;
        let mut tx = boundary
            .begin(
                db.get_mut().await?,
                mei.mutation_context("privacy.request.portal_submit"),
            )
            .await?;
        let first = privacy
            .portal_submit_in(&mut tx, &mei, RequestKind::Portability)
            .await?;
        let mut second =
            Box::pin(privacy.portal_submit(&mut waiting, &mei_old, RequestKind::Portability));
        assert!(
            tokio::time::timeout(Duration::from_secs(1), &mut second)
                .await
                .is_err(),
            "two sign-ins of one person must take one lock"
        );
        tx.commit().await?;
        let refused = second.await;
        assert!(matches!(refused, Err(Error::Refused(_))), "{refused:?}");
        first
    };
    for portal in [&mei, &mei_old] {
        assert_eq!(
            listed(privacy, db, portal).await?,
            [portability.id, submitted.id, recorded.id]
        );
    }
    println!("ok   two sign-ins of one person submitting at once leave one open request");

    // Mei has submitted two requests in 24 hours, one on each sign-in's contact.
    // Close them so only the limit (3 by default) can refuse.
    for id in [submitted.id, portability.id] {
        privacy
            .refuse(db.get_mut().await?, admin, id, 0, "Withdrawn by the person")
            .await?;
    }
    // The third is allowed: neither the request staff recorded on 925 nor
    // tenant 2's requests on the same IDs count. Then both sign-ins are refused.
    privacy
        .portal_submit(db.get_mut().await?, &mei, RequestKind::Portability)
        .await?;
    for portal in [&mei, &mei_old] {
        let refused = privacy
            .portal_submit(db.get_mut().await?, portal, RequestKind::Erasure)
            .await;
        assert!(
            matches!(&refused, Err(Error::Refused(why)) if why.contains("in the last 24 hours")),
            "{refused:?}"
        );
    }
    // Other people have their own count. Each transaction is dropped, so the
    // steps after this one start from the same requests.
    for portal in [other, quiet] {
        let mut tx = boundary
            .begin(
                db.get_mut().await?,
                portal.mutation_context("privacy.request.portal_submit"),
            )
            .await?;
        privacy
            .portal_submit_in(&mut tx, portal, RequestKind::Portability)
            .await?;
    }
    println!("ok   merged contacts share one rolling 24-hour limit, other people have their own");

    // The other customers still see only their own requests.
    assert_eq!(listed(privacy, db, other).await?, own);
    assert!(listed(privacy, db, quiet).await?.is_empty());
    println!("ok   another person and another tenant stay apart from merged contacts");
    Ok(())
}

async fn check_due_notice(
    db: &mut Db,
    app: &bilibi_web::App,
    pool: &bilibi_database_pool::Pool,
    admin: &Scope,
    request: i64,
    customer: i64,
) -> AnyResult<()> {
    use bilibi_base::{queue, schedule};

    let schedule = app
        .services
        .get::<schedule::Schedule>("base/schedule.store")?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .set_system(
            db,
            admin,
            schedule::PRINCIPAL,
            schedule::EXECUTE,
            Some(true),
        )
        .await?;
    let claimed = schedule
        .run_now(
            db.get_mut().await?,
            admin,
            bilibi_privacy::DUE_SCHEDULE,
            jiff::Timestamp::now(),
        )
        .await?
        .map_err(|refusal| format!("due scan was not queued: {refusal:?}"))?;

    let executor = queue::Executor::from_services(&app.services, pool, queue::Config::default())?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let workers = tokio::spawn(executor.run(stopped));
    let client = db.get().await?;
    let mut succeeded = false;
    for _ in 0..120 {
        let status: Option<String> = client
            .query_opt(
                "SELECT status FROM base_schedule_runs WHERE job_id=$1 ORDER BY id DESC LIMIT 1",
                &[&claimed.job.id()],
            )
            .await?
            .map(|row| row.get(0));
        if status.as_deref() == Some("succeeded") {
            succeeded = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    stop.send(true)?;
    workers.await??;
    assert!(succeeded, "due schedule did not succeed");
    let url = format!("/privacy/requests/{request}");
    let recipients: Vec<i64> = client
        .query("SELECT user_id FROM notifications WHERE tenant_id=$1 AND type='privacy.request' AND url=$2", &[&admin.tenant(), &url])
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert!(recipients.contains(&admin.user()));
    assert!(!recipients.contains(&customer));
    let actions: i64 = client
        .query_one(
            "SELECT count(*) FROM base_audit_actions WHERE tenant_id=$1 AND event='privacy.request.due_notice'",
            &[&admin.tenant()],
        )
        .await?
        .get(0);
    assert_eq!(
        actions, 1,
        "only the request with recipients records a due notice"
    );
    println!("ok   unclaimed portal request notifies staff intake and excludes the customer");
    Ok(())
}
