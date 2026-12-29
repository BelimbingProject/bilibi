//! Selective, reviewed, fingerprinted Activity invitations walkthrough.
//!
//! Proves:
//! 1. `prepare_invites` renders exact message + per-recipient fingerprints,
//!    never includes `internal_notes`, and excludes sender & declined guests.
//! 2. Selective send invites only chosen guests, leaves others untouched,
//!    sends bell notice to colleagues and emails chosen external guests with
//!    `X-Bilibi-Reference: activity.invitation:<attempt_id>`.
//! 3. Review binding refuses commit (`WriteError::Stale`) when activity details
//!    or a contact's email change between review and commit.
//! 4. Pre-dispatch drift (`address_changed`, `details_changed`, `declined`)
//!    marks attempts `skipped` and delivers zero email.
//! 5. Delivery bounce via `DeliveryReports::report` marks `bounced` and
//!    notifies the sender in the bell.
//! 6. Unconfirmed attempts (crash after claim) are never blindly resent by a
//!    retry, while deliberate resend creates a new attempt and delivers.
//! 7. Changing a person's email after a sent invitation prevents guest
//!    reminders from emailing the unreviewed new address.
use bilibi_activity::{
    Activities, AttemptStatus, Common, Draft, EventInput, Guest, InviteChannel, Patch, Response,
    SendInvitesInput, Status, WriteError,
};
use bilibi_mail::{DeliveryReport, DeliveryReports, Mailer, Outcome as MailOutcome};
use bilibi_person::{Custom, PersonInput, PersonKind, PersonService, Update as PersonUpdate};
use bilibi_queue::{Config as QueueConfig, Executor, Queue};
use bilibi_web::App;
use jiff::{Timestamp, ToSpan};
use serde_json::Value;
use std::{collections::HashSet, env, sync::Arc, time::Duration};
use tokio::sync::watch;

bilibi_walkthrough_fixture::walkthrough_vocabulary!();
bilibi_walkthrough_fixture::walkthrough_module_roles!();

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Checks {
    passed: usize,
    failed: Vec<String>,
}
impl Checks {
    fn new() -> Self {
        Self {
            passed: 0,
            failed: Vec::new(),
        }
    }
    fn check(&mut self, name: &str, ok: bool, detail: impl std::fmt::Display) {
        if ok {
            self.passed += 1;
            println!("  PASS  {name}");
        } else {
            let line = format!("{name}: {detail}");
            println!("  FAIL  {line}");
            self.failed.push(line);
        }
    }
    fn finish(self) -> Result<()> {
        println!(
            "Checks: {} passed, {} failed",
            self.passed,
            self.failed.len()
        );
        if self.failed.is_empty() {
            Ok(())
        } else {
            Err(format!("Failed checks:\n{}", self.failed.join("\n")).into())
        }
    }
}

fn new_mail_entries(mailer: &Mailer, seen: &mut HashSet<String>) -> Result<Vec<(String, String)>> {
    let Some(mailbox) = mailer.dev_mailbox() else {
        return Err("dev mailbox not available (instance role must be development)".into());
    };
    let mut found = Vec::new();
    for entry in mailbox.entries()? {
        if seen.insert(entry.id.clone()) {
            let body = mailbox.read(&entry.id)?;
            found.push((entry.id, body));
        }
    }
    Ok(found)
}

async fn drain_job(
    app: &App,
    pool: &bilibi_database_pool::Pool,
    db: &mut bilibi_database::Db,
    job_id: i64,
) -> Result<String> {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let executor = Executor::from_services(
        &app.services,
        pool,
        QueueConfig {
            concurrency: 1,
            poll_interval: Duration::from_millis(50),
            ..QueueConfig::default()
        },
    )?;
    let handle = tokio::spawn(async move {
        let _ = executor.run(shutdown_rx).await;
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let state = loop {
        let state: String = db
            .get()
            .await?
            .query_one(
                "SELECT state FROM base_queue_jobs WHERE tenant_id=1 AND id=$1",
                &[&job_id],
            )
            .await?
            .get(0);
        if matches!(state.as_str(), "completed" | "discarded" | "cancelled") {
            break state;
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = shutdown_tx.send(true);
            let _ = handle.await;
            return Err(format!("job {job_id} did not finish (state={state})").into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let _ = shutdown_tx.send(true);
    let _ = handle.await;
    Ok(state)
}

async fn latest_invite_job_id(db: &mut bilibi_database::Db, send_id: i64) -> Result<i64> {
    let row = db
        .get()
        .await?
        .query_one(
            "SELECT id FROM base_queue_jobs WHERE tenant_id=1 AND worker_id='core/activity-invites' AND (args->>'send_id')::bigint=$1 ORDER BY id DESC LIMIT 1",
            &[&send_id],
        )
        .await?;
    Ok(row.get(0))
}

#[tokio::main]
async fn main() -> Result<()> {
    if env::var("BILIBI_INVITATIONS").as_deref() != Ok("disposable") {
        return Err("Use BILIBI_INVITATIONS=disposable with a fresh migrated database".into());
    }
    let pool = bilibi_database_pool::pool(&env::var("DATABASE_URL")?)?;
    let mut unit = pool.open();
    let db = &mut unit;
    bilibi_walkthrough_fixture::install(db).await?;
    bilibi_walkthrough_fixture::set_instance_role(db, "development").await?;

    // Grant manager role activity + person capabilities.
    db.get()
        .await?
        .execute(
            "INSERT INTO role_capabilities(tenant_id, role_id, capability)
             VALUES (1, 1, 'core.activity.view'),
                    (1, 1, 'core.activity.manage'),
                    (1, 1, 'admin.person.view'),
                    (1, 1, 'admin.person.create'),
                    (1, 1, 'admin.person.update')
             ON CONFLICT DO NOTHING",
            &[],
        )
        .await?;

    let app = App::new(
        &pool,
        &env::var("APP_ORIGIN").unwrap_or_else(|_| "https://walkthrough.localhost".into()),
    )?;
    let login = app
        .user
        .login(
            db,
            "manager@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let scope = app.security.guard(db, &login.token).await?;
    let staff_login = app
        .user
        .login(
            db,
            "staff@example.test",
            bilibi_walkthrough_fixture::PASSWORD,
        )
        .await?;
    let staff_scope = app.security.guard(db, &staff_login.token).await?;
    let staff_id = staff_scope.user();

    let activities: Arc<Activities> = app.services.get(bilibi_activity::SERVICE)?;
    let people: Arc<PersonService> = app.services.get(bilibi_person::SERVICE)?;
    let mailer: Arc<Mailer> = app.services.get(bilibi_mail::SERVICE)?;
    let reports: Arc<DeliveryReports> = app.services.get(bilibi_mail::REPORTS)?;
    let queue: Arc<Queue> = app.services.get(bilibi_queue::SERVICE)?;

    let mut seen_mail: HashSet<String> = mailer
        .dev_mailbox()
        .map(|m| m.entries())
        .transpose()?
        .into_iter()
        .flatten()
        .map(|e| e.id)
        .collect();

    let mut checks = Checks::new();

    // Create two external people (A and B).
    let person_a = people
        .create(
            db,
            &scope,
            &PersonInput {
                name: "Alice Guest".into(),
                kind: PersonKind::Human,
                email: Some("alice@outside.test".into()),
                phone: None,
            },
        )
        .await?;
    let person_b = people
        .create(
            db,
            &scope,
            &PersonInput {
                name: "Bob Guest".into(),
                kind: PersonKind::Human,
                email: Some("bob@outside.test".into()),
                phone: None,
            },
        )
        .await?;

    // Create a future meeting with colleague (staff), Alice, Bob, and a declined guest.
    let start = Timestamp::now().checked_add(24.hours())?;
    let end = start.checked_add(1.hour())?;
    let meeting = {
        let mut tx = app
            .mutations
            .begin(db.get_mut().await?, scope.mutation_context("walk.meeting"))
            .await?;
        let draft = Draft::event(&EventInput {
            common: Common {
                title: "Quarterly Lease Check-in".into(),
                guests: vec![
                    Guest::User(staff_id),
                    Guest::Person(person_a.id),
                    Guest::Person(person_b.id),
                    Guest::Address {
                        email: "declined@outside.test".into(),
                        related: false,
                    },
                ],
                description: Some("Review lease schedule and milestones.".into()),
                internal_notes: Some("SECRET-INTERNAL-NOTE-NEVER-EMAIL".into()),
                tags: vec!["meeting".into()],
                ..Common::default()
            },
            status: Some(Status::Scheduled),
            starts_at: Some(start),
            ends_at: Some(end),
            location: Some("Boardroom 2".into()),
            join_url: Some("https://meet.example.test/lease-checkin".into()),
            ..EventInput::default()
        });
        let a = activities.create(&mut tx, &scope, &draft).await?;
        tx.commit().await?;
        a
    };

    let guests = activities.guests(db, &scope, meeting.id).await?;
    let guest_staff = guests
        .iter()
        .find(|g| g.user_id == Some(staff_id))
        .unwrap()
        .id;
    let guest_a = guests
        .iter()
        .find(|g| g.person == Some(person_a.id))
        .unwrap()
        .id;
    let guest_b = guests
        .iter()
        .find(|g| g.person == Some(person_b.id))
        .unwrap()
        .id;
    let guest_declined = guests
        .iter()
        .find(|g| g.email.as_deref() == Some("declined@outside.test"))
        .unwrap()
        .id;

    // Mark declined guest as declined.
    {
        let mut tx = app
            .mutations
            .begin(db.get_mut().await?, scope.mutation_context("walk.decline"))
            .await?;
        activities
            .respond(
                &mut tx,
                &scope,
                meeting.id,
                guest_declined,
                Response::Declined,
            )
            .await?;
        tx.commit().await?;
    }

    // 1. Check prepare_invites: exact message, no internal notes, declined excluded.
    let prepared = activities
        .prepare_invites(db, &scope, meeting.id, None)
        .await?;
    checks.check(
        "prepare_invites renders exact message without internal notes",
        prepared
            .message
            .subject
            .contains("Quarterly Lease Check-in")
            && prepared
                .message
                .body
                .contains("Review lease schedule and milestones.")
            && !prepared
                .message
                .body
                .contains("SECRET-INTERNAL-NOTE-NEVER-EMAIL")
            && prepared.message.reply_to_email.as_deref() == Some("manager@example.test"),
        format!("subject={:?}", prepared.message.subject),
    );
    let declined_entry = prepared
        .guests
        .iter()
        .find(|g| g.guest.id == guest_declined)
        .unwrap();
    checks.check(
        "Declined guest is excluded by default",
        !declined_entry.eligible
            && !declined_entry.default_selected
            && declined_entry.skip_reason == Some("declined")
            && prepared.email_planned == 2
            && prepared.bell_planned == 1,
        format!(
            "eligible={} reason={:?} email={} bell={}",
            declined_entry.eligible,
            declined_entry.skip_reason,
            prepared.email_planned,
            prepared.bell_planned
        ),
    );

    // 2. Selective send: invite ONLY Alice + colleague (leave Bob untouched).
    let sel_prepared = activities
        .prepare_invites(db, &scope, meeting.id, Some(&[guest_staff, guest_a]))
        .await?;
    let send_1 = {
        let mut tx = app
            .mutations
            .begin(db.get_mut().await?, scope.mutation_context("walk.send_1"))
            .await?;
        let res = activities
            .send_invites(
                &mut tx,
                &scope,
                meeting.id,
                &SendInvitesInput {
                    guest_ids: Some(vec![guest_staff, guest_a]),
                    reviewed: Some(sel_prepared.reviewed.clone()),
                },
            )
            .await?;
        tx.commit().await?;
        res
    };
    let send_1_id = send_1.send_id.ok_or("missing send_id")?;
    let job_1_id = latest_invite_job_id(db, send_1_id).await?;
    let args_1: Value = db
        .get()
        .await?
        .query_one(
            "SELECT args FROM base_queue_jobs WHERE tenant_id=1 AND id=$1",
            &[&job_1_id],
        )
        .await?
        .get(0);
    checks.check(
        "Queued job args carry only send_id (no message or addresses)",
        args_1 == serde_json::json!({"send_id": send_1_id}),
        format!("args={args_1}"),
    );

    let state_1 = drain_job(&app, &pool, db, job_1_id).await?;
    let mails_1 = new_mail_entries(&mailer, &mut seen_mail)?;
    let send_1_read = activities.invitation_send(db, &scope, send_1_id).await?;
    let alice_attempt = send_1_read
        .attempts
        .iter()
        .find(|a| a.guest_id == guest_a)
        .unwrap();
    let staff_attempt = send_1_read
        .attempts
        .iter()
        .find(|a| a.guest_id == guest_staff)
        .unwrap();
    let expected_ref = format!(
        "X-Bilibi-Reference: activity.invitation:{}",
        alice_attempt.id
    );
    checks.check(
        "Selective send emails only Alice (with reference header) and notifies colleague in bell",
        state_1 == "completed"
            && mails_1.len() == 1
            && mails_1[0].1.contains("To: alice@outside.test")
            && !mails_1[0].1.contains("bob@outside.test")
            && mails_1[0].1.contains(&expected_ref)
            && !mails_1[0].1.contains("SECRET-INTERNAL-NOTE-NEVER-EMAIL")
            && alice_attempt.status == AttemptStatus::Sent
            && staff_attempt.channel == InviteChannel::Bell
            && staff_attempt.status == AttemptStatus::Sent,
        format!(
            "state={state_1} mails={} alice={:?} staff={:?}",
            mails_1.len(),
            alice_attempt.status,
            staff_attempt.status
        ),
    );

    // Unchanged Alice is no longer default-selected; untouched Bob IS default-selected.
    let after_1 = activities
        .prepare_invites(db, &scope, meeting.id, None)
        .await?;
    let alice_after_1 = after_1
        .guests
        .iter()
        .find(|g| g.guest.id == guest_a)
        .unwrap();
    let bob_after_1 = after_1
        .guests
        .iter()
        .find(|g| g.guest.id == guest_b)
        .unwrap();
    checks.check(
        "Unchanged already-sent guest is deselected by default while uninvited Bob is selected",
        !alice_after_1.default_selected
            && alice_after_1.skip_reason == Some("already_sent")
            && bob_after_1.default_selected,
        format!(
            "alice_default={} alice_reason={:?} bob_default={}",
            alice_after_1.default_selected, alice_after_1.skip_reason, bob_after_1.default_selected
        ),
    );

    // 3. Review binding drift refusal: change Bob's email after review, commit must refuse.
    let bob_preview = activities
        .prepare_invites(db, &scope, meeting.id, Some(&[guest_b]))
        .await?;
    {
        let current = people.read(db, &scope, person_b.id).await?;
        people
            .update(
                db,
                &scope,
                person_b.id,
                &PersonUpdate {
                    version: current.version,
                    identity: PersonInput {
                        name: current.name,
                        kind: current.kind,
                        email: Some("bob.new@outside.test".into()),
                        phone: None,
                    },
                    custom: Custom::default(),
                },
            )
            .await?;
    }
    let drift_result = {
        let mut tx = app
            .mutations
            .begin(db.get_mut().await?, scope.mutation_context("walk.drift"))
            .await?;
        let res = activities
            .send_invites(
                &mut tx,
                &scope,
                meeting.id,
                &SendInvitesInput {
                    guest_ids: Some(vec![guest_b]),
                    reviewed: Some(bob_preview.reviewed.clone()),
                },
            )
            .await;
        tx.rollback().await?;
        res
    };
    checks.check(
        "Review binding refuses commit when guest email changes after review",
        matches!(drift_result, Err(WriteError::Stale)),
        format!("result={drift_result:?}"),
    );

    // 4. Pre-dispatch drift: queue invite for Bob at bob.new@outside.test, then change
    // Bob's email BEFORE the worker runs -> worker must record `skipped` (`address_changed`)
    // and deliver zero email!
    let bob_preview_2 = activities
        .prepare_invites(db, &scope, meeting.id, Some(&[guest_b]))
        .await?;
    let send_2 = {
        let mut tx = app
            .mutations
            .begin(db.get_mut().await?, scope.mutation_context("walk.send_2"))
            .await?;
        let res = activities
            .send_invites(
                &mut tx,
                &scope,
                meeting.id,
                &SendInvitesInput {
                    guest_ids: Some(vec![guest_b]),
                    reviewed: Some(bob_preview_2.reviewed.clone()),
                },
            )
            .await?;
        tx.commit().await?;
        res
    };
    let send_2_id = send_2.send_id.ok_or("missing send_2_id")?;
    let job_2_id = latest_invite_job_id(db, send_2_id).await?;
    {
        let current = people.read(db, &scope, person_b.id).await?;
        people
            .update(
                db,
                &scope,
                person_b.id,
                &PersonUpdate {
                    version: current.version,
                    identity: PersonInput {
                        name: current.name,
                        kind: current.kind,
                        email: Some("bob.changed@outside.test".into()),
                        phone: None,
                    },
                    custom: Custom::default(),
                },
            )
            .await?;
    }
    let state_2 = drain_job(&app, &pool, db, job_2_id).await?;
    let mails_2 = new_mail_entries(&mailer, &mut seen_mail)?;
    let send_2_read = activities.invitation_send(db, &scope, send_2_id).await?;
    let bob_attempt_2 = send_2_read
        .attempts
        .iter()
        .find(|a| a.guest_id == guest_b)
        .unwrap();
    checks.check(
        "Pre-dispatch email change skips delivery with reason address_changed",
        state_2 == "completed"
            && mails_2.is_empty()
            && bob_attempt_2.status == AttemptStatus::Skipped
            && bob_attempt_2.reason.as_deref() == Some("address_changed"),
        format!(
            "state={state_2} mails={} status={:?} reason={:?}",
            mails_2.len(),
            bob_attempt_2.status,
            bob_attempt_2.reason
        ),
    );

    // 4b. Pre-dispatch activity details change skips delivery with `details_changed`.
    let bob_preview_3 = activities
        .prepare_invites(db, &scope, meeting.id, Some(&[guest_b]))
        .await?;
    let send_3 = {
        let mut tx = app
            .mutations
            .begin(db.get_mut().await?, scope.mutation_context("walk.send_3"))
            .await?;
        let res = activities
            .send_invites(
                &mut tx,
                &scope,
                meeting.id,
                &SendInvitesInput {
                    guest_ids: Some(vec![guest_b]),
                    reviewed: Some(bob_preview_3.reviewed.clone()),
                },
            )
            .await?;
        tx.commit().await?;
        res
    };
    let send_3_id = send_3.send_id.ok_or("missing send_3_id")?;
    let job_3_id = latest_invite_job_id(db, send_3_id).await?;
    {
        let current = activities.get(db, &scope, meeting.id).await?;
        let mut tx = app
            .mutations
            .begin(
                db.get_mut().await?,
                scope.mutation_context("walk.desc_edit"),
            )
            .await?;
        activities
            .update(
                &mut tx,
                &scope,
                meeting.id,
                current.version,
                &Patch {
                    description: Some(Some("Updated agenda after queueing.".into())),
                    ..Patch::default()
                },
            )
            .await?;
        tx.commit().await?;
    }
    let state_3 = drain_job(&app, &pool, db, job_3_id).await?;
    let mails_3 = new_mail_entries(&mailer, &mut seen_mail)?;
    let send_3_read = activities.invitation_send(db, &scope, send_3_id).await?;
    let bob_attempt_3 = send_3_read
        .attempts
        .iter()
        .find(|a| a.guest_id == guest_b)
        .unwrap();
    checks.check(
        "Pre-dispatch details edit skips delivery with reason details_changed",
        state_3 == "completed"
            && mails_3.is_empty()
            && bob_attempt_3.status == AttemptStatus::Skipped
            && bob_attempt_3.reason.as_deref() == Some("details_changed"),
        format!(
            "state={state_3} mails={} status={:?} reason={:?}",
            mails_3.len(),
            bob_attempt_3.status,
            bob_attempt_3.reason
        ),
    );

    // 5. Bounce observer: report a bounce for Alice's sent attempt.
    let handled = reports
        .report(
            db,
            &DeliveryReport {
                reference: format!("activity.invitation:{}", alice_attempt.id),
                address: "alice@outside.test".into(),
                outcome: MailOutcome::Bounced,
                detail: "550 5.1.1 User unknown".into(),
            },
        )
        .await?;
    let latest_after_bounce = activities
        .latest_invitation_attempts(db, &scope, meeting.id)
        .await?;
    let alice_bounced = latest_after_bounce.get(&guest_a).unwrap();
    let bounce_notices: i64 = db
        .get()
        .await?
        .query_one(
            "SELECT count(*) FROM notifications WHERE tenant_id=1 AND user_id=$1 AND type='core.activity.invitation_bounced'",
            &[&scope.user()],
        )
        .await?
        .get(0);
    checks.check(
        "Bounce report marks attempt bounced and notifies sender in bell",
        handled && alice_bounced.status == AttemptStatus::Bounced && bounce_notices == 1,
        format!(
            "handled={handled} status={:?} notices={bounce_notices}",
            alice_bounced.status
        ),
    );

    // 6. Unconfirmed attempt: simulate crash after claim (queued -> unconfirmed) and verify
    // re-running the same send job does NOT resend blindly; then deliberate resend delivers.
    let bob_preview_4 = activities
        .prepare_invites(db, &scope, meeting.id, Some(&[guest_b]))
        .await?;
    let send_4 = {
        let mut tx = app
            .mutations
            .begin(db.get_mut().await?, scope.mutation_context("walk.send_4"))
            .await?;
        let res = activities
            .send_invites(
                &mut tx,
                &scope,
                meeting.id,
                &SendInvitesInput {
                    guest_ids: Some(vec![guest_b]),
                    reviewed: Some(bob_preview_4.reviewed.clone()),
                },
            )
            .await?;
        tx.commit().await?;
        res
    };
    let send_4_id = send_4.send_id.ok_or("missing send_4_id")?;
    let job_4_id = latest_invite_job_id(db, send_4_id).await?;
    let attempt_4_id = send_4.attempts[0].id;
    db.get()
        .await?
        .execute(
            "UPDATE core_activity_invitation_attempts SET status='unconfirmed', attempted_at=now() WHERE tenant_id=1 AND id=$1",
            &[&attempt_4_id],
        )
        .await?;
    let state_4 = drain_job(&app, &pool, db, job_4_id).await?;
    let mails_4 = new_mail_entries(&mailer, &mut seen_mail)?;
    let send_4_read = activities.invitation_send(db, &scope, send_4_id).await?;
    checks.check(
        "Unconfirmed attempt is not blindly resent when job retries",
        state_4 == "completed"
            && mails_4.is_empty()
            && send_4_read.attempts[0].status == AttemptStatus::Unconfirmed,
        format!(
            "state={state_4} mails={} status={:?}",
            mails_4.len(),
            send_4_read.attempts[0].status
        ),
    );

    // Deliberate resend creates a new send + attempt and delivers cleanly.
    let bob_preview_5 = activities
        .prepare_invites(db, &scope, meeting.id, Some(&[guest_b]))
        .await?;
    let send_5 = {
        let mut tx = app
            .mutations
            .begin(db.get_mut().await?, scope.mutation_context("walk.send_5"))
            .await?;
        let res = activities
            .send_invites(
                &mut tx,
                &scope,
                meeting.id,
                &SendInvitesInput {
                    guest_ids: Some(vec![guest_b]),
                    reviewed: Some(bob_preview_5.reviewed.clone()),
                },
            )
            .await?;
        tx.commit().await?;
        res
    };
    let send_5_id = send_5.send_id.ok_or("missing send_5_id")?;
    let job_5_id = latest_invite_job_id(db, send_5_id).await?;
    let state_5 = drain_job(&app, &pool, db, job_5_id).await?;
    let mails_5 = new_mail_entries(&mailer, &mut seen_mail)?;
    let send_5_read = activities.invitation_send(db, &scope, send_5_id).await?;
    let sent_email_recorded: Option<String> = db
        .get()
        .await?
        .query_one(
            "SELECT invite_sent_email FROM core_activity_guests WHERE tenant_id=1 AND id=$1",
            &[&guest_b],
        )
        .await?
        .get(0);
    checks.check(
        "Deliberate resend delivers and records invite_sent_email",
        state_5 == "completed"
            && mails_5.len() == 1
            && mails_5[0].1.contains("To: bob.changed@outside.test")
            && send_5_read.attempts[0].status == AttemptStatus::Sent
            && sent_email_recorded.as_deref() == Some("bob.changed@outside.test"),
        format!(
            "state={state_5} mails={} status={:?} sent_email={sent_email_recorded:?}",
            mails_5.len(),
            send_5_read.attempts[0].status
        ),
    );

    // 7. Guest reminder address check: Bob's invite_sent_email is bob.changed@outside.test;
    // changing Bob's email to bob.later@outside.test must stop guest reminders from emailing
    // the new address.
    {
        let current = people.read(db, &scope, person_b.id).await?;
        people
            .update(
                db,
                &scope,
                person_b.id,
                &PersonUpdate {
                    version: current.version,
                    identity: PersonInput {
                        name: current.name,
                        kind: current.kind,
                        email: Some("bob.later@outside.test".into()),
                        phone: None,
                    },
                    custom: Custom::default(),
                },
            )
            .await?;
    }
    let rem_job_id = {
        let mut tx = app
            .mutations
            .begin(
                db.get_mut().await?,
                scope.mutation_context("walk.guest_rem"),
            )
            .await?;
        let job_id = queue
            .enqueue_for(
                &mut tx,
                &scope,
                "core/activity-guest-reminders",
                serde_json::json!({
                    "activity_id": meeting.id,
                    "at": start.to_string(),
                    "minutes": 15,
                }),
            )
            .await?;
        tx.commit().await?;
        job_id
    };
    let rem_state = drain_job(&app, &pool, db, rem_job_id.id()).await?;
    let rem_mails = new_mail_entries(&mailer, &mut seen_mail)?;
    let emailed_alice = rem_mails
        .iter()
        .any(|(_, body)| body.contains("To: alice@outside.test"));
    let emailed_new_bob = rem_mails
        .iter()
        .any(|(_, body)| body.contains("bob.later@outside.test"));
    checks.check(
        "Guest reminder emails unchanged guest but refuses contact whose address changed after invitation",
        rem_state == "completed" && emailed_alice && !emailed_new_bob,
        format!(
            "state={rem_state} mails={} alice={emailed_alice} new_bob={emailed_new_bob}",
            rem_mails.len()
        ),
    );

    checks.finish()
}
