//! Running-database proof of `Consent::suppressed_on` (#1095): a sender of a
//! required message (an Activity organizer inviting or reminding a guest)
//! asks whether one recipient is stopped by an active suppression for the
//! reasons it names, on its own live scope and transaction, without the
//! Suppressions page's `core.consent.suppressions.view`. An unsuppressed
//! guest passes; hard-bounced and complained-about addresses and people are
//! stopped; an unrequested reason, another channel, another company, a lifted
//! suppression and another tenant's rows stop nothing; a company the role
//! does not reach, no `core.consent.check` and invalid input are refused.
//! A missing desk refuses a company even when the role reaches it (ADR 19). Explicit disposable DB
//! only; fails the executable when a check does not hold.
use bilibi_authz::grants::Grants;
use bilibi_consent::{
    Channel, Consent, Contact, Reason, SuppressionCheck, SuppressionFilter, SuppressionInput,
    WriteError, CHECK, SERVICE as CONSENT, SUPPRESSIONS_VIEW,
};
use bilibi_database::{Db, Error, MutationBoundary};
use bilibi_party_ids::PersonId;
use bilibi_tenancy::Scope;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// What an invitation gate asks: an active hard bounce or complaint.
const REQUIRED: &[Reason] = &[Reason::HardBounce, Reason::Complaint];
/// The organizer's company: the contractor's desk.
const COMPANY: i64 = 2;

fn ensure(ok: bool, message: &str) -> Result<()> {
    if ok {
        println!("  ok: {message}");
        Ok(())
    } else {
        Err(format!("FAIL {message}").into())
    }
}
fn address(value: &str) -> Contact {
    Contact {
        person: None,
        address: Some(value.into()),
    }
}
fn person(id: i64, value: &str) -> Contact {
    Contact {
        person: Some(PersonId::new(id).expect("person")),
        address: Some(value.into()),
    }
}
fn ask(company_id: i64, contact: Contact, reasons: &[Reason]) -> SuppressionCheck {
    SuppressionCheck {
        company_id,
        contact,
        channel: Channel::Email,
        reasons: reasons.to_vec(),
    }
}
fn refused(result: &std::result::Result<bool, WriteError>) -> bool {
    matches!(result, Err(WriteError::Access(_)))
}

struct Proof<'a> {
    consent: &'a Consent,
    boundary: &'a MutationBoundary,
}
impl Proof<'_> {
    async fn suppress(
        &self,
        db: &mut Db,
        scope: &Scope,
        company_id: i64,
        contact: Contact,
        reason: Reason,
    ) -> Result<i64> {
        let mut tx = self
            .boundary
            .begin(
                db.get_mut().await?,
                scope.mutation_context("walkthrough.consent"),
            )
            .await?;
        let input = SuppressionInput {
            company_id,
            contact,
            channel: Channel::Email,
            reason,
            evidence: None,
        };
        let suppression = self
            .consent
            .suppress(&mut tx, scope, &input)
            .await
            .map_err(|e| format!("suppress: {e:?}"))?;
        tx.commit().await?;
        Ok(suppression.id)
    }
    /// One gate question in the asker's own transaction, as the invitation
    /// worker asks it.
    async fn ask(
        &self,
        db: &mut Db,
        scope: &Scope,
        check: &SuppressionCheck,
    ) -> Result<std::result::Result<bool, WriteError>> {
        let tx = self
            .boundary
            .begin(
                db.get_mut().await?,
                scope.mutation_context("walkthrough.activity.invites"),
            )
            .await?;
        let answer = self.consent.suppressed_on(tx.sql(), scope, check).await;
        tx.rollback().await?;
        Ok(answer)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::var("BILIBI_DISPOSABLE_CONSENT_DEMO").as_deref() != Ok("yes") {
        return Err("explicit disposable DB opt-in required".into());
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
        // The seeds open a unit of their own: this one's connection goes back first.
        db.release();
        return Ok(bilibi_web::seed::production(&pool).await?);
    }
    // The admin keeps the suppressions in companies 1 and 2; the contractor
    // (person 2) works at a desk in company 2 only. Tenant 2's manager works
    // in company 100 and may check there.
    db.get().await?.batch_execute("INSERT INTO persons(id,tenant_id,code,name,kind) VALUES(4,1,'alex_admin','Alex Admin','human') ON CONFLICT DO NOTHING; \
        UPDATE users SET person_id=4 WHERE tenant_id=1 AND id=4; \
        INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(1,4,1),(1,4,2) ON CONFLICT DO NOTHING; \
        INSERT INTO persons(id,tenant_id,code,name,kind) VALUES(5,2,'other_manager','Other Manager','human') ON CONFLICT DO NOTHING; \
        UPDATE users SET person_id=5 WHERE tenant_id=2 AND id=5; \
        INSERT INTO user_desks(tenant_id,user_id,company_id) VALUES(2,5,100) ON CONFLICT DO NOTHING; \
        SELECT setval(pg_get_serial_sequence('persons','id'),(SELECT max(id) FROM persons));").await?;
    let app = bilibi_web::App::new(&pool, "http://localhost:35574")?;
    app.services
        .get::<Grants>("base/authz.grants")?
        .reconcile(db)
        .await?;
    // The organizer holds Staff and the assigned Consent handler role.
    db.get().await?.batch_execute("DELETE FROM principal_roles WHERE tenant_id=1 AND user_id=7; \
        INSERT INTO principal_roles(tenant_id,user_id,role_id) SELECT 1,7,id FROM roles WHERE tenant_id=1 AND code IN ('staff','consent_handler') AND is_system; \
        INSERT INTO role_capabilities(tenant_id,role_id,capability) VALUES(2,5,'core.consent.check') ON CONFLICT DO NOTHING").await?;
    async fn login(db: &mut Db, app: &bilibi_web::App, email: &str) -> Result<Scope> {
        let login = app
            .user
            .login(db, email, bilibi_walkthrough_fixture::PASSWORD)
            .await?;
        Ok(app.security.guard(db, &login.token).await?)
    }
    let admin = login(db, &app, "admin@example.test").await?;
    let organizer = login(db, &app, "contractor@example.test").await?;
    let other = login(db, &app, "manager@other.example.test").await?;
    let consent = app.services.get::<Consent>(CONSENT)?;
    let boundary = app
        .services
        .get::<MutationBoundary>("base/database.mutations")?;
    let proof = Proof {
        consent: &consent,
        boundary: &boundary,
    };

    println!("== The organizer: Consent handler, without the Suppressions page");
    ensure(
        consent.may(db, &organizer, CHECK).await?
            && !consent.may(db, &organizer, SUPPRESSIONS_VIEW).await?,
        "the organizer holds core.consent.check and not core.consent.suppressions.view",
    )?;
    for (company, contact, reason) in [
        (
            COMPANY,
            address("bounced@guest.example.test"),
            Reason::HardBounce,
        ),
        (
            COMPANY,
            address("complained@guest.example.test"),
            Reason::Complaint,
        ),
        (
            COMPANY,
            address("unsubscribed@guest.example.test"),
            Reason::Unsubscribe,
        ),
        (
            1,
            address("elsewhere@guest.example.test"),
            Reason::HardBounce,
        ),
        (
            COMPANY,
            Contact {
                person: Some(PersonId::new(1)?),
                address: None,
            },
            Reason::Complaint,
        ),
    ] {
        proof.suppress(db, &admin, company, contact, reason).await?;
    }
    let lifted = proof
        .suppress(
            db,
            &admin,
            COMPANY,
            address("lifted@guest.example.test"),
            Reason::HardBounce,
        )
        .await?;
    {
        let mut tx = boundary
            .begin(
                db.get_mut().await?,
                admin.mutation_context("walkthrough.consent"),
            )
            .await?;
        consent
            .lift(&mut tx, &admin, lifted, "delivered again")
            .await
            .map_err(|e| format!("lift: {e:?}"))?;
        tx.commit().await?;
    }
    // The other tenant suppresses the same address in its own company.
    proof
        .suppress(
            db,
            &other,
            100,
            address("clean@guest.example.test"),
            Reason::HardBounce,
        )
        .await?;

    println!("== The suppression list stays closed to the organizer");
    let listed = {
        let tx = boundary
            .begin(
                db.get_mut().await?,
                organizer.mutation_context("walkthrough.activity.invites"),
            )
            .await?;
        let listed = consent
            .suppressions_on(tx.sql(), &organizer, COMPANY, &SuppressionFilter::default())
            .await;
        tx.rollback().await?;
        listed
    };
    ensure(
        matches!(listed, Err(Error::Forbidden)),
        &format!("suppressions_on refuses the organizer ({:?})", listed.err()),
    )?;

    println!("== suppressed_on answers for one recipient");
    let cases = [
        (address("clean@guest.example.test"), REQUIRED, false, "an unsuppressed guest can be sent to (tenant 2's suppression of the same address does not count)"),
        (address(" Bounced@Guest.Example.TEST "), REQUIRED, true, "a hard-bounced address is stopped, matched after normalising"),
        (address("complained@guest.example.test"), REQUIRED, true, "a complained-about address is stopped"),
        (person(1, "clean@guest.example.test"), REQUIRED, true, "a complained-about person is stopped at any address"),
        (person(3, "bounced@guest.example.test"), REQUIRED, true, "a hard-bounced address is stopped whoever it belongs to"),
        (address("unsubscribed@guest.example.test"), REQUIRED, false, "an unsubscribe is not one of the requested reasons"),
        (address("unsubscribed@guest.example.test"), &[Reason::Unsubscribe][..], true, "an unsubscribe stops when it is requested"),
        (address("elsewhere@guest.example.test"), REQUIRED, false, "another company's suppression does not count"),
        (address("lifted@guest.example.test"), REQUIRED, false, "a lifted suppression stops nothing"),
    ];
    for (contact, reasons, expected, message) in cases {
        let answer = proof
            .ask(db, &organizer, &ask(COMPANY, contact, reasons))
            .await?
            .map_err(|e| format!("suppressed_on: {e:?}"))?;
        ensure(answer == expected, message)?;
    }
    let sms = SuppressionCheck {
        channel: Channel::Sms,
        ..ask(COMPANY, address("+60123456789"), REQUIRED)
    };
    ensure(
        matches!(proof.ask(db, &organizer, &sms).await?, Ok(false)),
        "an email suppression does not stop another channel",
    )?;

    println!("== The answer is read in the caller's transaction");
    {
        let mut tx = boundary
            .begin(
                db.get_mut().await?,
                organizer.mutation_context("walkthrough.activity.invites"),
            )
            .await?;
        let input = SuppressionInput {
            company_id: COMPANY,
            contact: address("fresh@guest.example.test"),
            channel: Channel::Email,
            reason: Reason::HardBounce,
            evidence: None,
        };
        consent
            .suppress(&mut tx, &organizer, &input)
            .await
            .map_err(|e| format!("suppress: {e:?}"))?;
        let seen = consent
            .suppressed_on(
                tx.sql(),
                &organizer,
                &ask(COMPANY, address("fresh@guest.example.test"), REQUIRED),
            )
            .await;
        tx.rollback().await?;
        ensure(
            matches!(seen, Ok(true)),
            "a suppression written earlier in the same uncommitted transaction stops the recipient",
        )?;
    }
    ensure(
        matches!(
            proof
                .ask(
                    db,
                    &organizer,
                    &ask(COMPANY, address("fresh@guest.example.test"), REQUIRED),
                )
                .await?,
            Ok(false)
        ),
        "after the rollback it stops nothing",
    )?;

    println!("== Refusals");
    let outside = proof
        .ask(
            db,
            &organizer,
            &ask(1, address("elsewhere@guest.example.test"), REQUIRED),
        )
        .await?;
    ensure(
        refused(&outside),
        &format!("a company where the organizer has no desk is refused ({outside:?})"),
    )?;
    let foreign = proof
        .ask(
            db,
            &other,
            &ask(COMPANY, address("bounced@guest.example.test"), REQUIRED),
        )
        .await?;
    ensure(
        refused(&foreign),
        &format!("another tenant's company is refused ({foreign:?})"),
    )?;
    let own = proof
        .ask(
            db,
            &other,
            &ask(100, address("bounced@guest.example.test"), REQUIRED),
        )
        .await?;
    ensure(
        matches!(own, Ok(false)),
        "tenant 2 sees none of tenant 1's suppressions in its own company",
    )?;
    let any = SuppressionCheck {
        channel: Channel::Any,
        ..ask(COMPANY, address("clean@guest.example.test"), REQUIRED)
    };
    ensure(
        matches!(
            proof.ask(db, &organizer, &any).await?,
            Err(WriteError::Invalid(_))
        ),
        "the channel must be the one the message is sent on",
    )?;
    ensure(
        matches!(
            proof
                .ask(
                    db,
                    &organizer,
                    &ask(COMPANY, address("clean@guest.example.test"), &[])
                )
                .await?,
            Err(WriteError::Invalid(_))
        ),
        "at least one reason is required",
    )?;
    ensure(
        matches!(
            proof
                .ask(db, &organizer, &ask(COMPANY, Contact::default(), REQUIRED))
                .await?,
            Err(WriteError::Invalid(_))
        ),
        "a person or an address is required",
    )?;
    // The scope is proved again on every call: a revoked role refuses at once.
    db.get()
        .await?
        .batch_execute("DELETE FROM principal_roles WHERE tenant_id=1 AND user_id=7")
        .await?;
    let revoked = proof
        .ask(
            db,
            &organizer,
            &ask(COMPANY, address("clean@guest.example.test"), REQUIRED),
        )
        .await?;
    ensure(
        refused(&revoked),
        &format!("without core.consent.check the organizer is refused ({revoked:?})"),
    )?;
    println!("suppression-check proof: every check held");
    Ok(())
}
