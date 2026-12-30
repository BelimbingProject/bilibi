//! Reminders: a per-tenant scheduled sweep (ADR 17) marks each open task,
//! call or meeting whose time has come as reminded and sends its assignee a
//! bell notification. When email is on for the activity (its own choice,
//! else its creator's default, else the tenant's), the notification carries an
//! email to the assignee ([`ReminderEmails`]) and the sweep queues the guests' emails (`guest_reminders.rs`). An
//! activity reminds at each of its offsets (its own, its creator's default,
//! else the tenant's lead time). The bell's To do lists the reader's open tasks, calls and meetings from the moment they
//! exist, without waiting for this sweep; a row opens the related record.
//! README, Reminders.
use crate::contributions::{REMINDER_EMAIL, REMINDER_MINUTES};
use crate::{Reference, Shape, RECORD, VIEW};
use bilibi_authz::holds_proof;
use bilibi_database::{Change, Db, Error, MutationBoundary, Result};
use bilibi_datetime::{DisplayPolicy, Format, Precision};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_notifications::{
    EmailWriter, Letter, LetterFuture, NotificationBoundary, Recipient, TodoBatch, TodoFuture,
    TodoItem, TodoQuery, TodoRole, TodoSource, TodoStep, EMAIL,
};
use bilibi_queue::{
    Execution, Handler, HandlerBinding, HandlerFuture, Outcome, Worker, HANDLERS, WORKERS,
};
use bilibi_records::Records;
use bilibi_schedule::{
    worker, Definition, Misfire, Overlap, Reach, Schedule, DEFINITIONS, EXECUTE,
};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::{Authentication, Scope};
use serde_json::{json, Value};
use std::{sync::Arc, time::SystemTime};

pub(crate) const HANDLER: &str = "core/activity.reminders";
/// The schedule definition this sweep is. `Schedule::runs_here` says whether
/// it can run in a tenant; the bell does not wait for it.
pub(crate) const DEFINITION: &str = "core/activity.reminders";
/// Shown on an open activity that would be reminded, when the sweep cannot
/// run here. The sweep runs as installed (ADR 47); a person who switched it
/// off, or a tenant that denied the principal, is the reason it cannot, so the
/// message names the fix.
pub(crate) const SITE_OFF: &str =
    "Reminders are off for this site. Ask your administrator to turn them on in Schedules.";

/// An open task, call or meeting with a time, whose own offsets were not
/// set to none. The page says [`SITE_OFF`] when the sweep cannot run.
pub(crate) fn wants_site_reminder(activity: &crate::Activity) -> bool {
    activity.shape() != Shape::Note
        && !activity.is_closed()
        && activity.starts_at.or(activity.due_at).is_some()
        && !activity
            .reminder_minutes
            .as_ref()
            .is_some_and(Vec::is_empty)
}
const WORKER: &str = "core/activity-reminders";
/// The assignee's reminder email, for `Notice::email`.
pub(crate) const EMAIL_KIND: &str = "activity_reminder";
/// Reminders per transaction, and transactions per run: a run reminds at
/// most `BATCH * BATCHES`; the next minute's run takes the rest.
const BATCH: i64 = 200;
const BATCHES: usize = 10;
/// Rows the bell shows, and the most it counts before saying `N+`.
const TODO_ROWS: i64 = 5;
const TODO_COUNT: i64 = 99;

macro_rules! provenance {
    () => {
        Provenance {
            module: crate::MODULE,
            source: file!(),
            line: line!(),
        }
    };
}

fn no_arguments(args: Value) -> Result<Value> {
    match args.as_object() {
        Some(object) if object.is_empty() => Ok(args),
        _ => Err(Error::Invalid),
    }
}
inventory::submit! { Contribution::new(WORKERS, WORKER, provenance!(), &Worker { max_attempts: 3, validate: |args| worker::validate(args, no_arguments) }) }
inventory::submit! { Contribution::new(HANDLERS, WORKER, provenance!(), &HandlerBinding { service: HANDLER, capability: EXECUTE }) }
inventory::submit! { Contribution::new(bilibi_queue::CAPABILITY_POLICIES, WORKER, provenance!(), &bilibi_schedule::TENANT_POLICY) }
inventory::submit! { Contribution::new(DEFINITIONS, DEFINITION, provenance!(), &Definition {
    name: "Remind assignees of due activities", expression: "* * * * *", timezone: "Etc/UTC",
    task_name: "Activity reminders", worker: WORKER, args: || json!({}),
    overlap: Overlap::Forbid, misfire: Misfire::Coalesce, reach: Reach::EachTenant, owner_route: None,
}) }

/// One activity the sweep reminded someone of.
struct Reminded {
    id: i64,
    assignee: i64,
    kind: Shape,
    title: String,
    due: Option<jiff::Timestamp>,
    /// The filing company, and who created it: where a guest reminder runs
    /// when the assignee cannot.
    company: i64,
    creator: i64,
    /// Whether this reminder is also emailed to the guests.
    email: bool,
    /// The smallest offset that came due: the reminder's own number.
    minutes: i32,
}

pub(crate) struct Sweep {
    pub schedule: Arc<Schedule>,
    pub authentication: Arc<Authentication>,
    pub notifications: Arc<NotificationBoundary>,
    pub settings: Arc<Settings>,
    pub mutations: Arc<MutationBoundary>,
    pub queue: Arc<bilibi_queue::Queue>,
}
impl Handler for Sweep {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(self.schedule.run(db, execution, args, async |db, _| {
            match self.sweep(db, execution).await {
                Ok(()) => Outcome::Completed,
                Err(error) => {
                    bilibi_module_registry::server_log!(
                        Error,
                        "error: activity reminders: {error}"
                    );
                    Outcome::Retry("activity_reminders_unavailable")
                }
            }
        }))
    }
}
impl Sweep {
    /// Finds what is due now in the job's tenant (level-triggered: a missed
    /// minute is caught by the next run) and reminds each assignee once.
    async fn sweep(&self, db: &mut Db, execution: &Execution) -> Result<()> {
        let scope = execution.scope().ok_or(Error::Internal)?;
        let (minutes, email) = {
            let client = db.get().await?;
            let minutes = self
                .settings
                .get(&**client, scope, Target::Tenant, REMINDER_MINUTES)
                .await?
                .value
                .as_i64()
                .unwrap_or(15);
            let email = self
                .settings
                .get(&**client, scope, Target::Tenant, REMINDER_EMAIL)
                .await?
                .value
                .as_bool()
                .unwrap_or(false);
            (minutes, email)
        };
        let mut reminded = Vec::new();
        for _ in 0..BATCHES {
            let batch = self.batch(db, execution, minutes, email).await?;
            let full = batch.len() as i64 == BATCH;
            reminded.extend(batch);
            if !full {
                break;
            }
        }
        for reminder in &reminded {
            if reminder.email && reminder.kind.timed() {
                self.queue_guests(db, execution, reminder).await;
            }
        }
        Ok(())
    }

    /// One transaction: reminds up to `BATCH` activities that have an offset
    /// due, writes each assignee a new bell notification, and wakes their
    /// To do after commit. Email stays a separate opt-in. An activity with
    /// several offsets due at once (the sweep was down) is reminded once.
    async fn batch(
        &self,
        db: &mut Db,
        execution: &Execution,
        minutes: i64,
        email: bool,
    ) -> Result<Vec<Reminded>> {
        let tenant = execution.tenant();
        let client = db.get_mut().await?;
        let mut tx = execution
            .begin(&mut *client, "core.activity.reminders")
            .await?;
        // The tenant's lead time is the one reminder of an activity with no
        // offsets of its own; `reminders_sent` marks it -1, so changing the
        // setting later does not remind again.
        let lead = i32::try_from(minutes).unwrap_or(15);
        // Lock what is due first: a write with no change is refused, so a
        // run with nothing due writes nothing.
        let due: Vec<i64> = tx
            .sql()
            .query(
                "SELECT b.id FROM core_activities b
                 WHERE b.tenant_id=$1 AND b.deleted_at IS NULL AND b.closed_at IS NULL AND b.status IS NOT NULL
                   AND EXISTS (SELECT 1 FROM unnest(COALESCE(b.reminder_minutes, ARRAY[$3::int])) AS o(m)
                               WHERE (CASE WHEN b.reminder_minutes IS NULL THEN -1 ELSE o.m END) <> ALL(b.reminders_sent)
                                 AND COALESCE(b.starts_at, b.due_at) - o.m * interval '1 minute' <= now())
                 ORDER BY COALESCE(b.starts_at, b.due_at), b.id
                 LIMIT $2 FOR UPDATE SKIP LOCKED",
                &[&tenant, &BATCH, &lead],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        if due.is_empty() {
            tx.rollback().await?;
            return Ok(Vec::new());
        }
        let reminded = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let rows = sql
                        .query(
                            "UPDATE core_activities a SET reminded_at=now(), reminders_sent=a.reminders_sent || f.keys
                             FROM (SELECT b.id, array_agg(CASE WHEN b.reminder_minutes IS NULL THEN -1 ELSE o.m END) AS keys, min(o.m) AS minutes
                                   FROM core_activities b, unnest(COALESCE(b.reminder_minutes, ARRAY[$3::int])) AS o(m)
                                   WHERE b.tenant_id=$1 AND b.id=ANY($2)
                                     AND (CASE WHEN b.reminder_minutes IS NULL THEN -1 ELSE o.m END) <> ALL(b.reminders_sent)
                                     AND COALESCE(b.starts_at, b.due_at) - o.m * interval '1 minute' <= now()
                                   GROUP BY b.id) f
                             WHERE a.tenant_id=$1 AND a.id=f.id
                             RETURNING a.id, a.assignee_user_id, (SELECT array_agg(t.code ORDER BY t.created_at,t.code) FROM core_activity_tags t WHERE t.tenant_id=a.tenant_id AND t.activity_id=a.id), a.subject, COALESCE(a.starts_at, a.due_at), a.reminded_at, a.company_id, a.created_by, COALESCE(a.reminder_email, $4), f.minutes",
                            &[&tenant, &due, &lead, &email],
                        )
                        .await?;
                    let mut reminded = Vec::with_capacity(rows.len());
                    let mut changes = Vec::with_capacity(rows.len());
                    for row in &rows {
                        let kind = Shape::of(&row.get::<_, Option<Vec<String>>>(2).unwrap_or_default());
                        let due = row
                            .get::<_, Option<SystemTime>>(4)
                            .and_then(|t| jiff::Timestamp::try_from(t).ok());
                        let at = jiff::Timestamp::try_from(row.get::<_, SystemTime>(5))
                            .map_err(|_| Error::Internal)?;
                        let minutes: i32 = row.get(9);
                        changes.push(Change {
                            kind: RECORD.into(),
                            id: row.get(0),
                            old: json!({"reminded_at": null}),
                            new: json!({"reminded_at": at.to_string(), "reminded_minutes": minutes}),
                        });
                        reminded.push(Reminded {
                            id: row.get(0),
                            assignee: row.get(1),
                            kind,
                            title: row.get(3),
                            due,
                            company: row.get(6),
                            creator: row.get(7),
                            email: row.get(8),
                            minutes,
                        });
                    }
                    Ok((reminded, changes))
                })
            })
            .await?;
        // The assignees, and the account guests of each call and meeting who
        // have not declined: the same people its To do row shows for.
        let mut people: Vec<i64> = reminded.iter().map(|r| r.assignee).collect();
        let timed: Vec<i64> = reminded
            .iter()
            .filter(|r| r.kind.timed())
            .map(|r| r.id)
            .collect();
        if !timed.is_empty() {
            let rows = tx
                .sql()
                .query(
                    "SELECT DISTINCT guest_user_id FROM core_activity_guests WHERE tenant_id=$1 AND activity_id=ANY($2) AND guest_user_id IS NOT NULL AND response<>'declined'",
                    &[&tenant, &timed],
                )
                .await?;
            people.extend(rows.iter().map(|row| row.get::<_, i64>(0)));
        }
        self.notifications.todos_changed_for(&mut tx, &people)?;
        let scope = execution.scope().ok_or(Error::Internal)?;
        for reminder in &reminded {
            let recipients = self
                .notifications
                .eligible(&tx, &[reminder.assignee])
                .await?;
            if recipients.is_empty() {
                continue;
            }
            let subject: String = reminder.title.chars().take(140).collect();
            let notice =
                bilibi_notifications::Notice::new(format!("{}: {subject}", what(reminder.kind)))
                    .kind("core.activity.reminder")
                    .url(format!("/activities/{}", reminder.id))
                    .icon("calendar")
                    .email(EMAIL_KIND, reminder.id);
            self.notifications
                .notify(&mut tx, scope, &recipients, &notice)
                .await?;
        }
        tx.commit().await?;
        Ok(reminded)
    }

    /// Queues the email to the guests without an account (a call or meeting
    /// with someone to remind) as the assignee, else the creator: the job
    /// asks every invitation gate as that person, as an invitation does. A
    /// failure is logged and not retried.
    async fn queue_guests(&self, db: &mut Db, execution: &Execution, reminder: &Reminded) {
        if let Err(error) = self.try_queue_guests(db, execution, reminder).await {
            bilibi_module_registry::server_log!(
                Error,
                "error: activity {} guest reminders could not be queued: {error}",
                reminder.id
            );
        }
    }
    async fn try_queue_guests(
        &self,
        db: &mut Db,
        execution: &Execution,
        reminder: &Reminded,
    ) -> Result<()> {
        let tenant = execution.tenant();
        let Some(due) = reminder.due else {
            return Ok(());
        };
        let client = db.get_mut().await?;
        let anyone = client
            .query_opt(
                "SELECT 1 FROM core_activity_guests WHERE tenant_id=$1 AND activity_id=$2 AND guest_user_id IS NULL AND response<>'declined' AND invite_sent_at IS NOT NULL LIMIT 1",
                &[&tenant, &reminder.id],
            )
            .await?
            .is_some();
        if !anyone {
            return Ok(());
        }
        for user in [reminder.assignee, reminder.creator] {
            let Ok(scope) = self
                .authentication
                .authenticate_job(&**client, tenant, user, Some(reminder.company))
                .await
            else {
                continue;
            };
            let mut tx = self
                .mutations
                .begin(
                    &mut *client,
                    scope.mutation_context("core.activity.guest_reminders"),
                )
                .await?;
            self.queue
                .enqueue_next(
                    &mut tx,
                    execution,
                    &scope,
                    crate::guest_reminders::WORKER,
                    json!({"activity_id": reminder.id, "at": due.to_string(), "minutes": reminder.minutes}),
                )
                .await?;
            tx.commit().await?;
            return Ok(());
        }
        Ok(())
    }
}

/// The assignee's reminder email, written when its queued job runs: the kind,
/// title and when, and a link to the activity. Notes and the description stay
/// in Bilibi.
pub(crate) struct ReminderEmails {
    pub authentication: Arc<Authentication>,
    pub notifications: Arc<NotificationBoundary>,
    pub settings: Arc<Settings>,
    pub locales: Arc<bilibi_locale::Locales>,
    pub display: Arc<DisplayPolicy>,
    pub templates: Arc<bilibi_templates::Templates>,
    /// The public origin emailed links point at (`APP_ORIGIN`).
    pub origin: String,
}
impl EmailWriter for ReminderEmails {
    fn write<'a>(
        &'a self,
        db: &'a mut Db,
        recipient: Recipient<'a>,
        _kind: &'a str,
        record: i64,
    ) -> LetterFuture<'a> {
        Box::pin(self.letter(db, recipient.tenant(), recipient.user(), record))
    }
}
impl ReminderEmails {
    /// `None` once the activity is closed, deleted or someone else's, or the
    /// assignee is to get no email.
    async fn letter(&self, db: &mut Db, tenant: i64, user: i64, id: i64) -> Result<Option<Letter>> {
        let client = db.get().await?;
        let Some(row) = client
            .query_opt(
                "SELECT (SELECT array_agg(t.code ORDER BY t.created_at,t.code) FROM core_activity_tags t WHERE t.tenant_id=a.tenant_id AND t.activity_id=a.id), a.subject, COALESCE(a.starts_at, a.due_at), a.company_id, a.reminder_email FROM core_activities a WHERE a.tenant_id=$1 AND a.id=$2 AND a.assignee_user_id=$3 AND a.deleted_at IS NULL AND a.closed_at IS NULL AND a.status IS NOT NULL",
                &[&tenant, &id, &user],
            )
            .await?
        else {
            return Ok(None);
        };
        let kind = Shape::of(&row.get::<_, Option<Vec<String>>>(0).unwrap_or_default());
        let title: String = row.get(1);
        let due = row
            .get::<_, Option<SystemTime>>(2)
            .and_then(|t| jiff::Timestamp::try_from(t).ok());
        // An assignee who can no longer sign in is not mailed.
        let assignee = match self
            .authentication
            .authenticate(&**client, tenant, user, String::new())
            .await
        {
            Ok(assignee) => assignee,
            Err(Error::Unauthorized | Error::Forbidden | Error::NotFound) => return Ok(None),
            Err(error) => return Err(error),
        };
        let wanted = match row.get::<_, Option<bool>>(4) {
            Some(own) => own,
            None => self
                .settings
                .get(&**client, &assignee, Target::Tenant, REMINDER_EMAIL)
                .await?
                .value
                .as_bool()
                .unwrap_or(false),
        };
        if !wanted
            && !self
                .notifications
                .chose(client, tenant, user, EMAIL)
                .await?
        {
            return Ok(None);
        }
        let locale = self.locales.resolve(&**client, &assignee, None).await?;
        let company =
            bilibi_party_ids::OrganisationId::new(row.get(3)).map_err(|_| Error::Internal)?;
        // The mail has no browser to format `Local`: the display context reads
        // it as the site zone, and Company and UTC stay themselves. A failed
        // preference read falls back to the stored UTC text rather than
        // dropping the mail.
        let when = match due {
            Some(at) => match self
                .display
                .display(&**client, &assignee, Some(company), locale.locale)
                .await
            {
                Ok(display) => display.render(at, Format::DateTime, Precision::Minute).text,
                Err(_) => at.strftime("%Y-%m-%d %H:%M UTC").to_string(),
            },
            None => String::new(),
        };
        let (timing, unused) = if kind == Shape::Task {
            ("due_line", "starts_line")
        } else {
            ("starts_line", "due_line")
        };
        let wording = self
            .templates
            .wording(
                &**client,
                &assignee,
                crate::wording::REMINDER,
                Some(company),
                locale.locale,
                (
                    &[
                        ("what", bilibi_templates::Value::Text(what(kind))),
                        ("title", bilibi_templates::Value::Text(&title)),
                        ("when", bilibi_templates::Value::Text(&when)),
                    ],
                    &[unused],
                ),
            )
            .await?;
        let link = format!("{}/activities/{id}", self.origin);
        Ok(Some(Letter {
            subject: wording["subject"].clone(),
            body: format!(
                "{}\n{}\n\n{}\n{link}\n",
                wording["intro"], wording[timing], wording["link_label"]
            ),
            link: Some(link),
        }))
    }
}

fn what(kind: Shape) -> &'static str {
    match kind {
        Shape::Task => "Task due",
        Shape::Call => "Call",
        Shape::Meeting => "Meeting",
        Shape::Note => "Note",
    }
}

/// Open work this reader is part of. A repeating series contributes only its
/// next open occurrence for them, never every future one.
pub(crate) const NEXT_OPEN: &str = "(a.series_id IS NULL OR a.id IN (SELECT DISTINCT ON (n.series_id) n.id FROM core_activities n \
     WHERE n.tenant_id=$1 AND n.series_id IS NOT NULL AND n.deleted_at IS NULL AND n.closed_at IS NULL AND n.status IS NOT NULL \
       AND (n.assignee_user_id=$2 OR (n.starts_at IS NOT NULL AND EXISTS (SELECT 1 FROM core_activity_guests g WHERE g.tenant_id=n.tenant_id AND g.activity_id=n.id AND g.guest_user_id=$2 AND g.response<>'declined'))) \
     ORDER BY n.series_id, COALESCE(n.starts_at, n.due_at) NULLS LAST, n.id))";

/// The bell's To do rows. What is
/// assigned to the reader and what they are invited to are two reads, each
/// through its own index: joined by an OR, PostgreSQL reads every open
/// activity of the tenant. A series keeps its next open occurrence, as
/// [`NEXT_OPEN`] does for the lists. `$1` tenant, `$2` user, `$3` company, `$4` since.
/// A guest account occurs once per activity. Exclude the assignee from
/// that branch so UNION ALL can feed the badge limit without first hashing
/// every row. Filter only after choosing the next occurrence of each series.
const TODO: &str = "WITH mine AS MATERIALIZED (
        SELECT a.id, a.series_id, COALESCE(a.starts_at, a.due_at) AS at, a.company_id, a.created_at FROM core_activities a
        WHERE a.tenant_id=$1 AND a.assignee_user_id=$2 AND a.deleted_at IS NULL AND a.closed_at IS NULL AND a.status IS NOT NULL
        UNION ALL
        SELECT a.id, a.series_id, a.starts_at, a.company_id, a.created_at FROM core_activity_guests g JOIN core_activities a ON a.tenant_id=g.tenant_id AND a.id=g.activity_id
        WHERE g.tenant_id=$1 AND g.guest_user_id=$2 AND g.response<>'declined' AND a.assignee_user_id IS DISTINCT FROM $2
          AND a.starts_at IS NOT NULL AND a.deleted_at IS NULL AND a.closed_at IS NULL AND a.status IS NOT NULL
    ), upcoming AS (
        SELECT * FROM mine WHERE series_id IS NULL
        UNION ALL
        (SELECT DISTINCT ON (series_id) * FROM mine WHERE series_id IS NOT NULL ORDER BY series_id, at NULLS LAST, id)
    ), filtered AS (
        SELECT id, at FROM upcoming
        WHERE ($3::bigint IS NULL OR company_id=$3)
          AND ($4::timestamptz IS NULL OR created_at >= $4)
    )";

const PREVIEW: &str = ", shown AS (
        SELECT id, at, count(*) OVER () AS total FROM filtered ORDER BY at NULLS LAST, id LIMIT $5
    )
    SELECT a.id, (SELECT array_agg(t.code ORDER BY t.created_at,t.code) FROM core_activity_tags t WHERE t.tenant_id=a.tenant_id AND t.activity_id=a.id), a.subject, a.related_kind, a.related_id, s.at, s.total, a.company_id, a.created_at, a.assignee_user_id=$2
    FROM shown s JOIN core_activities a ON a.tenant_id=$1 AND a.id=s.id ORDER BY s.at NULLS LAST, s.id";

/// The bell's To do: the reader's open tasks, calls and meetings, soonest
/// first, from the moment they exist. Those assigned to them, and calls and
/// meetings they are an account guest of and have not declined. A series
/// shows only its next open occurrence. A past due time is marked overdue.
/// A row opens the related record when the reader may view it, else the activity.
pub(crate) struct Todos {
    pub authentication: Arc<Authentication>,
    pub records: Arc<Records>,
}
pub(crate) const TODO_KEY: &str = "core.activity";

impl TodoSource for Todos {
    fn key(&self) -> &'static str {
        TODO_KEY
    }
    fn role(&self) -> TodoRole {
        TodoRole::Do
    }
    fn label(&self) -> &'static str {
        "Activities"
    }
    fn read<'a>(&'a self, db: &'a mut Db, scope: &'a Scope, query: TodoQuery) -> TodoFuture<'a> {
        Box::pin(async move {
            let rows = {
                let client = db.get().await?;
                let scope = self.authentication.reprove(&**client, scope).await?;
                if !holds_proof(&**client, &scope, VIEW).await? {
                    return Err(Error::Forbidden);
                }
                let since = query.since.map(SystemTime::from);
                if query.counts_only {
                    let count: i64 = client.query_one(
                        &format!("{TODO} SELECT count(*) FROM (SELECT 1 FROM filtered LIMIT $5) counted"),
                        &[&scope.tenant(), &scope.user(), &query.company_id, &since, &(TODO_COUNT + 1)],
                    ).await?.get(0);
                    return Ok(TodoBatch {
                        count: count.min(TODO_COUNT) as usize,
                        more: count > TODO_COUNT,
                        ..Default::default()
                    });
                }
                client
                    .query(
                        &format!("{TODO}{PREVIEW}"),
                        &[
                            &scope.tenant(),
                            &scope.user(),
                            &query.company_id,
                            &since,
                            &TODO_ROWS,
                        ],
                    )
                    .await?
            };
            // Each row carries the whole count.
            let count: i64 = rows.first().map_or(0, |row| row.get(6));
            let batch = TodoBatch {
                count: count.min(TODO_COUNT) as usize,
                more: count > TODO_COUNT,
                see_all: Some("/activities?display=list&mine=todo".into()),
                ..Default::default()
            };
            let related: Vec<Reference> = rows
                .iter()
                .filter_map(|row| {
                    Some(Reference::new(
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                })
                .collect();
            let named = self.records.resolve(db, scope, &related).await?;
            let mut named = named.into_iter();
            let mut items = Vec::with_capacity(rows.len());
            for row in &rows {
                let id: i64 = row.get(0);
                let kind = Shape::of(&row.get::<_, Option<Vec<String>>>(1).unwrap_or_default());
                let has_related = row.get::<_, Option<String>>(3).is_some();
                let path = if has_related {
                    named
                        .next()
                        .filter(|r| r.label.is_some())
                        .and_then(|r| r.path)
                } else {
                    None
                };
                items.push(TodoItem {
                    title: format!("{}: {}", kind.label(), row.get::<_, String>(2)),
                    url: path.unwrap_or_else(|| format!("/activities/{id}")),
                    record_kind: RECORD.into(),
                    record_id: id.to_string(),
                    company_id: Some(row.get(7)),
                    reason: if row.get::<_, Option<bool>>(9) == Some(true) {
                        "Assigned to you"
                    } else {
                        "You’re invited"
                    }
                    .into(),
                    amount: None,
                    due_at: row
                        .get::<_, Option<SystemTime>>(5)
                        .map(jiff::Timestamp::try_from)
                        .transpose()
                        .map_err(|_| Error::Invalid)?,
                    since: jiff::Timestamp::try_from(row.get::<_, SystemTime>(8))
                        .map_err(|_| Error::Invalid)?,
                    next: Some(TodoStep {
                        operation: "core.activity.get",
                        input: json!({"id":id}),
                    }),
                });
            }
            Ok(TodoBatch {
                oldest_due: items.first().and_then(|item| item.due_at),
                items,
                ..batch
            })
        })
    }
}
