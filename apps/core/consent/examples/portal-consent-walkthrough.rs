//! End-to-end proof of `core/consent`'s customer-scoped `PortalScope` door
//! (issue #1031): re-sealing, `core.consent.portal.manage` enforcement,
//! primary-company targeting, per-purpose/per-channel decisions audited as
//! `actor_role = customer` with `Source::Portal` and `Capture::Web`, history
//! reads, and cross-person isolation.
use bilibi_consent::{
    Answer, Capture, Channel, Consent, Contact, PortalDecisionInput, Question, Refusal, Source,
    WriteError, PORTAL_MANAGE, SERVICE,
};
use bilibi_database::{Context, Error, MutationBoundary};
use bilibi_tenancy::{Authentication, PortalScope};
use std::time::Duration;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Failure = Box<dyn std::error::Error + Send + Sync>;

async fn create_customer(
    db: &mut bilibi_database::Db,
    user_id: i64,
    email: &str,
    name: &str,
    person_id: i64,
    grant_role: bool,
) -> Result<(), Failure> {
    let client = db.get_mut().await?;
    let tx = client.transaction().await?;
    tx.execute(
        "WITH identity AS (
            INSERT INTO user_identities(kind,tenant_id,email,password_hash,email_verified_at)
            VALUES ('customer',1,$1,'unused',now())
            ON CONFLICT (tenant_id,lower(email)) WHERE deleted_at IS NULL AND kind='customer'
            DO UPDATE SET email=EXCLUDED.email RETURNING id
        )
        INSERT INTO users(id,tenant_id,identity_id,kind,name,person_id)
        SELECT $2,1,id,'customer',$3,$4 FROM identity
        ON CONFLICT (id) DO UPDATE SET name=EXCLUDED.name, person_id=EXCLUDED.person_id",
        &[&email, &user_id, &name, &person_id],
    )
    .await?;
    tx.execute(
        "DELETE FROM principal_roles WHERE tenant_id=1 AND user_id=$1",
        &[&user_id],
    )
    .await?;
    if grant_role {
        tx.execute(
            "INSERT INTO principal_roles(tenant_id,user_id,role_id)
             SELECT 1,$1,id FROM roles WHERE tenant_id=1 AND code='portal_customer'
             ON CONFLICT DO NOTHING",
            &[&user_id],
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn seal_customer(
    db: &bilibi_database::Db,
    auth: &Authentication,
    user_id: i64,
) -> Result<PortalScope, Failure> {
    let client = db.get().await?;
    let scope = auth
        .authenticate(&**client, 1, user_id, String::new())
        .await?;
    Ok(PortalScope::seal(scope)?)
}

#[tokio::main]
async fn main() -> Result<(), Failure> {
    if std::env::var("BILIBI_CONSENT_PORTAL_DEMO").as_deref() != Ok("disposable") {
        return Err(
            "set BILIBI_CONSENT_PORTAL_DEMO=disposable and use a disposable migrated DATABASE_URL"
                .into(),
        );
    }
    let pool = bilibi_database_pool::pool(&std::env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    let app = bilibi_web::App::new(&pool, "http://consent-portal.localhost")?;
    app.services
        .get::<bilibi_authz::grants::Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    {
        let client = db.get().await?;
        bilibi_picklists::provision_deployment(&**client, 1).await?;
        let description: String = client
            .query_one(
                "SELECT description FROM roles WHERE tenant_id=1 AND code='portal_customer'",
                &[],
            )
            .await?
            .get(0);
        assert_eq!(
            description,
            "Every customer an invitation admits: its own portal home and account, and its own contact details"
        );
    }
    let consent = app.services.get::<Consent>(SERVICE)?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let auth = app
        .services
        .get::<Authentication>("base/tenancy.authentication")?;

    // Ensure a second person exists in tenant 1 for isolation checks.
    let person2_id: i64 = {
        let client = db.get().await?;
        client
            .query_one(
                "INSERT INTO persons(tenant_id,code,name,kind,email)
                 VALUES (1,'P-CONSENT-2','Second Portal Person','human','second-consent@example.test')
                 ON CONFLICT (tenant_id,code) DO UPDATE SET name=EXCLUDED.name RETURNING id",
                &[],
            )
            .await?
            .get(0)
    };
    let primary_company = 2_i64;
    let assignments = db
        .get()
        .await?
        .execute(
            "UPDATE tenant_primary_companies SET company_id=$1 WHERE tenant_id=1",
            &[&primary_company],
        )
        .await?;
    assert_eq!(assignments, 1);

    create_customer(db, 911, "consent-c1@example.test", "Customer One", 1, true).await?;
    create_customer(
        db,
        912,
        "consent-c2@example.test",
        "Customer Two",
        person2_id,
        true,
    )
    .await?;
    create_customer(
        db,
        913,
        "consent-unauth@example.test",
        "Unauthorized Customer",
        1,
        false,
    )
    .await?;

    let c1 = seal_customer(db, &auth, 911).await?;
    let c2 = seal_customer(db, &auth, 912).await?;
    let unauth = seal_customer(db, &auth, 913).await?;

    // 1. Unauthorized customer is refused on every portal door method.
    assert!(matches!(
        consent.portal_purposes(db, &unauth).await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        consent.portal_for_person(db, &unauth).await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        consent.portal_history(db, &unauth, None, None).await,
        Err(Error::Forbidden)
    ));
    {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(client, unauth.mutation_context("consent.portal.test"))
            .await?;
        let res = consent
            .portal_record_in(
                &mut tx,
                &unauth,
                &PortalDecisionInput {
                    purpose: "marketing".into(),
                    channel: Channel::Email,
                    granted: true,
                },
            )
            .await;
        assert!(matches!(res, Err(WriteError::Access(Error::Forbidden))));
    }
    println!("ok   unauthorized customer refused ({PORTAL_MANAGE})");

    // 2. Active purposes are readable through PortalScope.
    let purposes = consent.portal_purposes(db, &c1).await?;
    assert!(purposes.iter().any(|c| c.value == "marketing"));
    assert!(purposes.iter().any(|c| c.value == "service"));
    println!("ok   portal_purposes returns active tenant purposes");

    // 3. System transaction context is refused even with a valid PortalScope.
    {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(client, Context::system(1, "portal", "spoof"))
            .await?;
        let res = consent
            .portal_record_in(
                &mut tx,
                &c1,
                &PortalDecisionInput {
                    purpose: "marketing".into(),
                    channel: Channel::Email,
                    granted: true,
                },
            )
            .await;
        assert!(matches!(res, Err(WriteError::Access(Error::Forbidden))));
    }
    println!("ok   portal_record_in refuses non-customer mutation context");

    // 4. Customer 1 records per-purpose, per-channel decisions audited as customer.
    let record = |purpose: &str, channel: Channel, granted: bool| PortalDecisionInput {
        purpose: purpose.into(),
        channel,
        granted,
    };
    let d1 = {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(client, c1.mutation_context("core.consent.portal.record"))
            .await?;
        let d = consent
            .portal_record_in(&mut tx, &c1, &record("marketing", Channel::Email, true))
            .await?;
        tx.commit().await?;
        d
    };
    assert_eq!(d1.company_id, primary_company);
    assert_eq!(d1.contact.person, Some(c1.person()));
    assert_eq!(d1.contact.address, None);
    assert_eq!(d1.source, Source::Portal);
    assert_eq!(d1.captured_on, Capture::Web);
    assert_eq!(d1.recorded_by, Some(911));
    assert_eq!(d1.recorded_principal, None);
    assert_eq!(d1.version, 1);

    // Check audit row carries actor_role = 'customer'.
    let (audit_actor, audit_role): (i64, Option<String>) = {
        let client = db.get().await?;
        let row = client
            .query_one(
                "SELECT actor_id, actor_role FROM base_audit_mutations
                 WHERE tenant_id=1 AND auditable_type='core.consent.decision' AND auditable_id=$1",
                &[&d1.id.to_string()],
            )
            .await?;
        (row.get(0), row.get(1))
    };
    assert_eq!(audit_actor, 911);
    assert_eq!(audit_role.as_deref(), Some("customer"));
    println!("ok   portal_record_in audits as customer with Source::Portal and Capture::Web");

    // Record additional channels & update marketing/email to v2 (withdrawn).
    for input in [
        record("marketing", Channel::Sms, false),
        record("service", Channel::Any, true),
        record("marketing", Channel::Email, false),
    ] {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(client, c1.mutation_context("core.consent.portal.record"))
            .await?;
        let decision = consent.portal_record_in(&mut tx, &c1, &input).await?;
        tx.commit().await?;
        assert_eq!(decision.company_id, primary_company);
    }

    // 5. Standing and history reflect per-purpose, per-channel versions.
    let standing = consent.portal_for_person(db, &c1).await?;
    assert_eq!(standing.current.len(), 3);
    let email_cur = standing
        .current
        .iter()
        .find(|c| c.purpose == "marketing" && c.channel == Channel::Email)
        .ok_or("missing marketing/email current")?;
    assert!(!email_cur.granted && email_cur.version == 2);
    let hist = consent
        .portal_history(db, &c1, Some("marketing"), Some(Channel::Email))
        .await?;
    assert_eq!(hist.len(), 2);
    assert!(hist[0].granted && hist[0].version == 1);
    assert!(!hist[1].granted && hist[1].version == 2);
    assert_eq!(hist[0].recorded_at, d1.recorded_at);
    assert_eq!(hist[0].source, Source::Portal);
    assert_eq!(hist[0].captured_on, Capture::Web);
    assert_eq!(hist[1].recorded_at, email_cur.recorded_at);
    println!("ok   portal_for_person and portal_history return per-purpose/per-channel state");

    // 6. Customer 2 sees zero of Customer 1's consent records.
    assert!(consent.portal_for_person(db, &c2).await?.current.is_empty());
    assert!(consent
        .portal_history(db, &c2, None, None)
        .await?
        .is_empty());
    let second_decision_id = {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(client, c2.mutation_context("core.consent.portal.record"))
            .await?;
        let decision = consent
            .portal_record_in(&mut tx, &c2, &record("service", Channel::Voice, true))
            .await?;
        tx.commit().await?;
        decision.id
    };
    let recorded_person: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT person_id FROM core_consent_decisions WHERE tenant_id=1 AND id=$1",
            &[&second_decision_id],
        )
        .await?
        .get(0);
    assert_eq!(recorded_person, person2_id);
    let own = consent.portal_history(db, &c2, None, None).await?;
    assert_eq!(own.len(), 1);
    assert!(own[0].purpose == "service" && own[0].channel == Channel::Voice && own[0].granted);
    let first = consent.portal_history(db, &c1, None, None).await?;
    assert_eq!(first.len(), 4);
    assert!(first.iter().all(|entry| entry.channel != Channel::Voice));
    println!("ok   cross-person isolation holds");

    // 7. Staff dispatch check observes customer's portal decisions.
    // Staff work-target checks require a desk in the target company (ADR 19).
    db.get()
        .await?
        .execute(
            "WITH staff_person AS (
                 INSERT INTO persons(tenant_id,code,name,kind)
                 VALUES(1,'alex_admin','Alex Admin','human')
                 ON CONFLICT (tenant_id,code) DO UPDATE SET name=EXCLUDED.name
                 RETURNING id
             ), staff_account AS (
                 UPDATE users SET person_id=(SELECT id FROM staff_person)
                 WHERE tenant_id=1 AND id=4 RETURNING person_id
             )
             INSERT INTO user_desks(tenant_id,person_id,company_id)
             SELECT 1,person_id,$1 FROM staff_account ON CONFLICT DO NOTHING",
            &[&primary_company],
        )
        .await?;
    let staff_login = app
        .user
        .login(
            db,
            "admin@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let staff = app.security.guard(db, &staff_login.token).await?;
    let email_ans = consent
        .preview(
            db,
            &staff,
            &Question {
                company_id: primary_company,
                contact: Contact {
                    person: Some(c1.person()),
                    address: None,
                },
                channel: Channel::Email,
                purpose: "marketing".into(),
            },
        )
        .await?;
    assert_eq!(email_ans, Answer::Refused(Refusal::Withdrawn));
    let service_ans = consent
        .preview(
            db,
            &staff,
            &Question {
                company_id: primary_company,
                contact: Contact {
                    person: Some(c1.person()),
                    address: None,
                },
                channel: Channel::Email,
                purpose: "service".into(),
            },
        )
        .await?;
    assert_eq!(service_ans, Answer::Allowed);
    println!("ok   staff eligibility check honors customer portal decisions");

    // 8. Invalid purpose is rejected.
    {
        let client = db.get_mut().await?;
        let mut tx = boundary
            .begin(client, c1.mutation_context("core.consent.portal.record"))
            .await?;
        let res = consent
            .portal_record_in(
                &mut tx,
                &c1,
                &record("nonexistent_purpose", Channel::Email, true),
            )
            .await;
        assert!(matches!(res, Err(WriteError::Invalid(_))));
    }
    println!("ok   invalid purpose rejected");

    let next_primary = 4_i64;
    let mut transfer_client = bilibi_walkthrough_fixture::checking().await?;
    let mut transfer = boundary
        .begin(
            &mut transfer_client,
            staff.mutation_context("company.primary.assign"),
        )
        .await?;
    assert_eq!(
        bilibi_company::assign(&mut transfer, staff.tenant(), next_primary, true).await?,
        bilibi_company::AssignmentStatus::Transferred
    );
    let mut withdrawal = boundary
        .begin(
            db.get_mut().await?,
            c1.mutation_context("core.consent.portal.record"),
        )
        .await?;
    let withdrawal_pid = backend_pid(withdrawal.sql()).await?;
    let input = record("service", Channel::Email, false);
    let withdrawal_result = consent.portal_record_in(&mut withdrawal, &c1, &input);
    let decision = {
        tokio::pin!(withdrawal_result);
        tokio::select! {
            _ = &mut withdrawal_result => return Err("withdrawal finished before the transfer committed".into()),
            result = wait_blocked(transfer.sql(), withdrawal_pid) => result?,
        }
        transfer.commit().await?;
        tokio::time::timeout(Duration::from_secs(5), withdrawal_result).await??
    };
    withdrawal.commit().await?;
    assert_eq!(
        decision_company(db, decision.id).await?,
        (next_primary, false)
    );
    println!("ok   withdrawal waits for a primary transfer and lands on the new primary");

    let last_primary = 2_i64;
    let mut withdrawal = boundary
        .begin(
            db.get_mut().await?,
            c1.mutation_context("core.consent.portal.record"),
        )
        .await?;
    let decision = consent
        .portal_record_in(
            &mut withdrawal,
            &c1,
            &record("service", Channel::Email, true),
        )
        .await?;
    let mut transfer = boundary
        .begin(
            &mut transfer_client,
            staff.mutation_context("company.primary.assign"),
        )
        .await?;
    let transfer_pid = backend_pid(transfer.sql()).await?;
    {
        let assignment = bilibi_company::assign(&mut transfer, staff.tenant(), last_primary, true);
        tokio::pin!(assignment);
        tokio::select! {
            _ = &mut assignment => return Err("transfer finished before the withdrawal committed".into()),
            result = wait_blocked(withdrawal.sql(), transfer_pid) => result?,
        }
        withdrawal.commit().await?;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), assignment).await??,
            bilibi_company::AssignmentStatus::Transferred
        );
    }
    transfer.commit().await?;
    assert_eq!(
        decision_company(db, decision.id).await?,
        (next_primary, true)
    );
    println!(
        "ok   primary transfer waits for a withdrawal and the decision lands on the old primary"
    );

    let mut revoker_client = bilibi_walkthrough_fixture::checking().await?;
    let revoke = revoker_client.transaction().await?;
    revoke
        .execute(
            "UPDATE users SET status='suspended' WHERE tenant_id=1 AND id=912",
            &[],
        )
        .await?;
    let mut write = boundary
        .begin(
            db.get_mut().await?,
            c2.mutation_context("core.consent.portal.record"),
        )
        .await?;
    let write_pid = backend_pid(write.sql()).await?;
    let revoked_input = record("marketing", Channel::Email, true);
    let write_result = consent.portal_record_in(&mut write, &c2, &revoked_input);
    let refused = {
        tokio::pin!(write_result);
        tokio::select! {
            _ = &mut write_result => return Err("write finished before the revocation committed".into()),
            result = wait_blocked(&revoke, write_pid) => result?,
        }
        revoke.commit().await?;
        tokio::time::timeout(Duration::from_secs(5), write_result).await?
    };
    assert!(matches!(
        refused,
        Err(WriteError::Access(Error::Unauthorized | Error::Forbidden))
    ));
    drop(write);
    let revoked_rows: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM core_consent_decisions WHERE tenant_id=1 AND person_id=$1 AND purpose='marketing'",
            &[&person2_id],
        )
        .await?
        .get(0);
    assert_eq!(revoked_rows, 0);
    db.get()
        .await?
        .execute(
            "UPDATE users SET status='active' WHERE tenant_id=1 AND id=912",
            &[],
        )
        .await?;
    println!("ok   write racing a revocation is refused and records nothing");
    Ok(())
}

async fn backend_pid(client: &impl tokio_postgres::GenericClient) -> Result<i32, Failure> {
    Ok(client
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .get(0))
}

async fn wait_blocked(
    holder: &impl tokio_postgres::GenericClient,
    waiter: i32,
) -> Result<(), Failure> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let blocked: bool = holder
                .query_one(
                    "SELECT pg_backend_pid()=ANY(pg_blocking_pids($1))",
                    &[&waiter],
                )
                .await?
                .get(0);
            if blocked {
                return Ok::<(), Failure>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?
}

async fn decision_company(db: &bilibi_database::Db, decision: i64) -> Result<(i64, bool), Failure> {
    let row = db
        .get()
        .await?
        .query_one(
            "SELECT company_id,granted FROM core_consent_decisions WHERE tenant_id=1 AND id=$1",
            &[&decision],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}
