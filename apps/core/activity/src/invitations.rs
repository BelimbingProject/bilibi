//! Invitations: Send invites stores an approved snapshot of the message and
//! chosen recipients privately (`core_activity_invitation_sends` and
//! `core_activity_invitation_attempts`), notifies eligible account guests in
//! the bell, and queues this worker (`core/activity-invites`) with `{send_id}`.
//!
//! At dispatch the worker rechecks the sender's live rights, activity standing
//! (not closed, still ahead, message and reply-to unchanged), each guest's
//! standing (still on the activity, not declined, address unchanged, every
//! contributed [`InvitationGate`] allows it), claims the attempt (`unconfirmed`)
//! before network I/O, and delivers the approved snapshot through `base/mail`
//! with a stable Message-ID and `X-Bilibi-Reference` for bounce reports.
//! Known temporary relay errors retry; permanent failures settle `failed`;
//! crashes or ambiguous relay errors stay `unconfirmed` without a blind resend.
use crate::contributions::{MAIL_MONITOR, MAIL_SETTLE};
use crate::invite_plan::render_message;
use crate::model::email_shape;
use crate::store::{self, system, time};
use crate::{Activity, GuestRow, GUEST_RECORD, MANAGE};
use bilibi_database::{Change, Context, Db, Error, MutationBoundary, MutationTransaction, Result};
use bilibi_datetime::{DisplayContext, Format, Mode, Precision};
use bilibi_mail::{
    reference, Address, DeliveryReport, Mailer, Message, ObserveFuture, Observer, OBSERVERS,
    REFERENCE_HEADER,
};
use bilibi_module_registry::{Consumer, Contribution, Entry, Provenance};
use bilibi_notifications::{Notice, NotificationBoundary};
use bilibi_party_ids::{OrganisationId, PersonId};
use bilibi_principal_directory::{PrincipalDirectory, PrincipalKind, PrincipalRef, Query};
use bilibi_queue::{
    Ended, Ending, EndingBinding, EndingFuture, Execution, Handler, HandlerBinding, HandlerFuture,
    Outcome, Worker, ENDINGS, HANDLERS, WORKERS,
};
use bilibi_settings::{Settings, Target};
use bilibi_tenancy::{Authentication, ProofClient, ProofFuture, ReadClient, Scope};
use jiff::Timestamp;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, OnceLock},
};

/// The registry Domains contribute an [`InvitationGate`] to.
pub const INVITATION_GATES: &str = "core/activity.invitation_gates";
/// `X-Bilibi-Reference` kind for invitation delivery bounce reports.
pub const REFERENCE_KIND: &str = "activity.invitation";
pub(crate) const WORKER: &str = "core/activity-invites";
pub(crate) const HANDLER: &str = "core/activity.invites";
pub(crate) const ENDED: &str = "core/activity.invites_ended";
const UNSENT_GUEST: &str =
    "COALESCE(COALESCE(g.invite_sent_for_at, g.invite_sent_at) < g.invited_at, true)";

/// Who an invitation email would go to: the guest's person, when it is one,
/// and the address it would be sent to.
#[derive(Clone, Debug)]
pub struct Invitee {
    pub person: Option<PersonId>,
    pub email: String,
}

pub type GateFuture<'a> = Pin<Box<dyn Future<Output = Result<bool>> + Send + 'a>>;

/// A Domain's say on emailing an invitee, contributed under
/// [`INVITATION_GATES`] (CX asks its consent register). Core never names the
/// Domain; with no gate contributed, every usable address is emailed.
pub struct InvitationGate {
    /// Whether the sender may ask this gate (holds its capability). Send
    /// invites is refused when anyone is to be emailed and a gate says no.
    pub may_ask: for<'a> fn(&'a dyn ProofClient, &'a Scope) -> ProofFuture<'a, bool>,
    /// Whether `invitee` may be emailed now, asked as the sender inside the
    /// worker's transaction, so the gate can log its answer there. `key` is
    /// the same for every retry of one invitation to one guest, so a gate
    /// that logs can answer a retry from its log.
    pub allow: for<'a> fn(
        &'a mut MutationTransaction<'_>,
        &'a Scope,
        &'a Invitee,
        &'a str,
    ) -> GateFuture<'a>,
}

fn validate(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    for entry in entries {
        entry.get::<InvitationGate>()?;
    }
    Ok(())
}
inventory::submit! { Consumer::new::<InvitationGate>(INVITATION_GATES, crate::MODULE, validate) }

pub(crate) fn gates() -> impl Iterator<Item = &'static InvitationGate> {
    inventory::iter::<Contribution>
        .into_iter()
        .filter(|entry| entry.consumer == INVITATION_GATES)
        .filter_map(|entry| entry.get::<InvitationGate>().ok())
}

/// Whether the sender may ask every gate.
pub(crate) async fn may_ask(client: &dyn ProofClient, scope: &Scope) -> Result<bool> {
    for gate in gates() {
        if !(gate.may_ask)(client, scope).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

macro_rules! provenance {
    () => {
        Provenance {
            module: crate::MODULE,
            source: file!(),
            line: line!(),
        }
    };
}

/// `{send_id}` (or legacy `{activity_id, invited_at}`).
fn arguments(args: Value) -> Result<Value> {
    let object = args.as_object().ok_or(Error::Invalid)?;
    if object.len() == 1 {
        let send_id = object.get("send_id").and_then(Value::as_i64);
        if send_id.is_some_and(|id| id > 0) {
            return Ok(args);
        }
        return Err(Error::Invalid);
    }
    let id = object.get("activity_id").and_then(Value::as_i64);
    let at = object
        .get("invited_at")
        .and_then(Value::as_str)
        .filter(|at| at.len() <= 40)
        .and_then(|at| at.parse::<Timestamp>().ok());
    if object.len() != 2 || id.is_none_or(|id| id <= 0) || at.is_none() {
        return Err(Error::Invalid);
    }
    Ok(args)
}
inventory::submit! { Contribution::new(WORKERS, WORKER, provenance!(), &Worker { max_attempts: 5, validate: arguments }) }
inventory::submit! { Contribution::new(HANDLERS, WORKER, provenance!(), &HandlerBinding { service: HANDLER, capability: MANAGE }) }
inventory::submit! { Contribution::new(ENDINGS, WORKER, provenance!(), &EndingBinding { service: ENDED, principal: MAIL_MONITOR, capability: MAIL_SETTLE }) }
inventory::submit! { Contribution::new(OBSERVERS, "core/activity.invitation_delivery", provenance!(), &Observer {
    kind: REFERENCE_KIND,
    observe: observe_delivery,
}) }

/// Services the bounce observer needs to mark a bounced attempt and notify its sender.
#[derive(Clone)]
pub(crate) struct BounceDesk {
    pub mutations: Arc<MutationBoundary>,
    pub authentication: Arc<Authentication>,
    pub notifications: Arc<NotificationBoundary>,
    pub changes: tokio::sync::broadcast::Sender<bilibi_ui::page::Change>,
}

static BOUNCE_DESK: OnceLock<BounceDesk> = OnceLock::new();
pub(crate) fn bind_bounce_desk(desk: BounceDesk) -> bilibi_module_registry::Result<()> {
    let _ = BOUNCE_DESK.set(desk);
    Ok(())
}

fn observe_delivery<'a>(
    db: &'a mut Db,
    record: &'a str,
    report: &'a DeliveryReport,
) -> ObserveFuture<'a> {
    Box::pin(async move {
        let Ok(attempt_id) = record.parse::<i64>() else {
            return Ok(false);
        };
        let Some(desk) = BOUNCE_DESK.get() else {
            return Ok(false);
        };
        desk.record_bounce(db, attempt_id, &report.address)
            .await
            .map_err(|error| bilibi_mail::Error::Report(error.to_string()))
    })
}

impl BounceDesk {
    async fn record_bounce(&self, db: &mut Db, attempt_id: i64, address: &str) -> Result<bool> {
        let lower_addr = address.trim().to_ascii_lowercase();
        let (tenant, activity_id, guest_id, sender_id, target_email) = {
            let client = db.get().await?;
            let Some(row) = client
                .query_opt(
                    "SELECT a.tenant_id, a.activity_id, a.guest_id, s.sender_user_id, a.target_email
                     FROM core_activity_invitation_attempts a
                     JOIN core_activity_invitation_sends s
                       ON s.tenant_id = a.tenant_id AND s.id = a.send_id
                     WHERE a.id = $1
                       AND a.channel = 'email'
                       AND a.status IN ('sent', 'unconfirmed')
                       AND lower(a.target_email) = $2",
                    &[&attempt_id, &lower_addr],
                )
                .await?
            else {
                return Ok(false);
            };
            (
                row.get::<_, i64>(0),
                row.get::<_, i64>(1),
                row.get::<_, i64>(2),
                row.get::<_, i64>(3),
                row.get::<_, String>(4),
            )
        };
        let sender_scope = {
            let client = db.get().await?;
            self.authentication
                .authenticate(&**client, tenant, sender_id, String::new())
                .await
                .ok()
        };
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                &mut *client,
                Context::system(tenant, MAIL_MONITOR, "core.activity.invite.bounced"),
            )
            .await?;
        let marked = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let rows = sql
                        .query(
                            "UPDATE core_activity_invitation_attempts
                             SET status = 'bounced', reason = 'bounced', settled_at = now()
                             WHERE tenant_id = $1 AND id = $2 AND status IN ('sent', 'unconfirmed')
                             RETURNING id",
                            &[&tenant, &attempt_id],
                        )
                        .await?;
                    let changes = rows
                        .iter()
                        .map(|_| Change {
                            kind: GUEST_RECORD.into(),
                            id: guest_id,
                            old: json!({"activity_id": activity_id, "invitation_status": "sent"}),
                            new: json!({"activity_id": activity_id, "invitation_status": "bounced", "attempt_id": attempt_id}),
                        })
                        .collect::<Vec<_>>();
                    Ok((!changes.is_empty(), changes))
                })
            })
            .await?;
        if !marked {
            tx.rollback().await?;
            return Ok(false);
        }
        if let Some(scope) = sender_scope {
            self.notifications
                .notify(
                    &mut tx,
                    &scope,
                    &[sender_id],
                    &Notice::new(format!("Invitation to {target_email} bounced"))
                        .kind("core.activity.invitation_bounced")
                        .body(format!(
                            "The invitation to {target_email} bounced. Check the address, then send again."
                        ))
                        .url(format!("/activities/{activity_id}"))
                        .icon("envelope"),
                )
                .await?;
        }
        tx.commit().await?;
        let _ = self
            .changes
            .send(bilibi_ui::page::Change { tenant, user: None });
        Ok(true)
    }
}

/// Queue's ending hook for [`WORKER`]: settles any still-queued attempts as
/// `failed` and winds back unsettled `invited_at` on the guest rows so nobody
/// stays pending forever.
pub(crate) struct InvitesEnded {
    pub changes: tokio::sync::broadcast::Sender<bilibi_ui::page::Change>,
}
impl Ending for InvitesEnded {
    fn ended<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        job: &'a Ended,
    ) -> EndingFuture<'a> {
        Box::pin(async move {
            if scope.principal() != Some(MAIL_MONITOR) {
                return Err(Error::Forbidden);
            }
            let changes = self.changes.clone();
            let tenant = scope.tenant();
            tx.after_commit(move || {
                let _ = changes.send(bilibi_ui::page::Change { tenant, user: None });
            });
            if let Some(send_id) = job.args.get("send_id").and_then(Value::as_i64) {
                let reason = match job.state {
                    bilibi_queue::State::Discarded => "retries_exhausted",
                    _ => "job_cancelled",
                };
                return settle_send_ended(tx, scope, send_id, reason).await;
            }
            let id = job.args["activity_id"].as_i64().ok_or(Error::Invalid)?;
            let invited_at: Timestamp = job.args["invited_at"]
                .as_str()
                .and_then(|at| at.parse().ok())
                .ok_or(Error::Invalid)?;
            clear_unsent(tx, scope, id, invited_at).await
        })
    }
}

async fn settle_send_ended(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    send_id: i64,
    reason: &'static str,
) -> Result<()> {
    let tenant = scope.tenant();
    let Some(send_row) = tx
        .sql()
        .query_opt(
            "SELECT activity_id, requested_at FROM core_activity_invitation_sends WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &send_id],
        )
        .await?
    else {
        return Ok(());
    };
    let activity_id: i64 = send_row.get(0);
    let requested_at = time(Some(send_row.get(1)))?.ok_or(Error::Internal)?;

    tx.mutate(move |sql| {
        Box::pin(async move {
            let rows = sql
                .query(
                    "UPDATE core_activity_invitation_attempts
                     SET status='failed', reason=$3, settled_at=now()
                     WHERE tenant_id=$1 AND send_id=$2 AND channel='email' AND status='queued'
                     RETURNING id, guest_id",
                    &[&tenant, &send_id, &reason],
                )
                .await?;
            let changes = rows
                .iter()
                .map(|row| Change {
                    kind: GUEST_RECORD.into(),
                    id: row.get(1),
                    old: json!({"activity_id": activity_id, "send_id": send_id, "invitation_status": "queued"}),
                    new: json!({"activity_id": activity_id, "send_id": send_id, "invitation_status": "failed", "reason": reason}),
                })
                .collect();
            Ok(((), changes))
        })
    })
    .await?;

    clear_unsent(tx, scope, activity_id, requested_at).await
}

/// Settles unsettled guest rows for `invited_at` back to `invite_sent_for_at`.
/// Never touches a later resend or an earlier accepted send's `invite_sent_at`.
async fn clear_unsent(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    id: i64,
    invited_at: Timestamp,
) -> Result<()> {
    let tenant = scope.tenant();
    let waiting: Vec<i64> = tx
        .sql()
        .query(
            &format!(
                "SELECT g.id FROM core_activity_guests g
                 JOIN core_activities a ON a.tenant_id=g.tenant_id AND a.id=g.activity_id AND a.deleted_at IS NULL
                 WHERE g.tenant_id=$1 AND g.activity_id=$2 AND g.invited_at=$3 AND g.guest_user_id IS NULL
                   AND {UNSENT_GUEST}
                 ORDER BY g.id FOR UPDATE OF g"
            ),
            &[&tenant, &id, &system(Some(invited_at))],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    if waiting.is_empty() {
        return Ok(());
    }
    tx.mutate(move |sql| {
        Box::pin(async move {
            let rows = sql
                .query(
                    "UPDATE core_activity_guests SET invited_at=invite_sent_for_at WHERE tenant_id=$1 AND id=ANY($2) RETURNING id,invited_at",
                    &[&tenant, &waiting],
                )
                .await?;
            let changes = rows
                .iter()
                .map(|row| {
                    Ok(Change {
                        kind: GUEST_RECORD.into(),
                        id: row.get(0),
                        old: json!({"activity_id": id, "invited_at": invited_at.to_string()}),
                        new: json!({"activity_id": id, "invited_at": store::time(row.get(1))?.map(|at| at.to_string())}),
                    })
                })
                .collect::<Result<_>>()?;
            Ok(((), changes))
        })
    })
    .await
}

async fn settle_completed(
    client: &mut tokio_postgres::Client,
    execution: &Execution,
    scope: &Scope,
    id: i64,
    invited_at: Timestamp,
) -> Result<()> {
    let mut tx = execution.begin(client, "core.activity.invite").await?;
    clear_unsent(&mut tx, scope, id, invited_at).await?;
    tx.commit().await
}

/// A person's email as the reader may read it: none when restricted or
/// masked for them, retired, or not an address.
pub(crate) async fn person_email(
    client: &dyn ReadClient,
    scope: &Scope,
    person: PersonId,
) -> Result<Option<String>> {
    let person = match bilibi_person::read_person(client, scope, person).await {
        Ok(person) => person,
        Err(Error::NotFound | Error::Forbidden) => return Ok(None),
        Err(error) => return Err(error),
    };
    if person.retired_at.is_some() || person.masked.iter().any(|f| f == "email") {
        return Ok(None);
    }
    Ok(person.email.filter(|email| email_shape(email)))
}

/// Guest email addresses the reader may use, by guest id: an address
/// guest's own, a person's through Core Person. Account guests are reached in
/// the bell and have none here.
pub(crate) async fn guest_emails(
    client: &dyn ReadClient,
    scope: &Scope,
    guests: &[GuestRow],
) -> Result<HashMap<i64, String>> {
    let mut emails = HashMap::new();
    for guest in guests {
        let email = match (guest.user_id, guest.person, &guest.email) {
            (None, Some(person), _) => person_email(client, scope, person).await?,
            (None, None, Some(email)) => Some(email.clone()),
            _ => None,
        };
        if let Some(address) = email.and_then(|email| Address::new(None, &email).ok()) {
            emails.insert(guest.id, address.email);
        }
    }
    Ok(emails)
}

/// The activity's time as its filing company reads it, named, and in UTC:
/// "6 Nov 2026, 10:00 – 11:00 (Asia/Kuala_Lumpur); 02:00 – 03:00 UTC".
pub(crate) async fn when(
    settings: &Settings,
    client: &dyn ReadClient,
    scope: &Scope,
    activity: &Activity,
) -> Result<String> {
    let company = OrganisationId::new(activity.company_id).map_err(|_| Error::Internal)?;
    let zone = match settings
        .get(
            client,
            scope,
            Target::Company(company),
            bilibi_datetime::TIMEZONE_KEY,
        )
        .await
    {
        Ok(resolved) => resolved.value.as_str().map(str::to_owned),
        Err(Error::NotFound | Error::Forbidden) => None,
        Err(error) => return Err(error),
    }
    .filter(|zone| bilibi_datetime::valid_timezone(zone))
    .unwrap_or_else(|| bilibi_datetime::DEFAULT_TIMEZONE.to_owned());
    let display = DisplayContext {
        mode: Mode::Company,
        timezone: zone.clone(),
        locale: bilibi_locale::FALLBACK,
    };
    let show = |at: Timestamp| display.render(at, Format::DateTime, Precision::Minute);
    let Some(start) = activity.starts_at else {
        return Ok(String::new());
    };
    let start = show(start);
    let end = activity.ends_at.map(show);
    let (local, utc) = match &end {
        Some(end) => (
            format!("{} – {}", start.company, end.company),
            format!("{} – {}", start.utc, end.utc),
        ),
        None => (start.company.clone(), start.utc.clone()),
    };
    Ok(if local == utc {
        utc
    } else {
        format!("{local} ({zone}); {utc}")
    })
}

enum DeliveryFailure {
    Temporary,
    Permanent(&'static str),
    Ambiguous,
}

fn classify_mail_error(error: &bilibi_mail::Error) -> DeliveryFailure {
    match error {
        bilibi_mail::Error::Config(_) => DeliveryFailure::Permanent("mail_not_configured"),
        bilibi_mail::Error::Invalid => DeliveryFailure::Permanent("invalid_message"),
        bilibi_mail::Error::Report(_) => DeliveryFailure::Permanent("delivery_refused"),
        bilibi_mail::Error::Delivery(detail) => {
            let lower = detail.to_ascii_lowercase();
            // Known 5xx / permanent SMTP refusals never retry.
            if lower.contains("550")
                || lower.contains("551")
                || lower.contains("552")
                || lower.contains("553")
                || lower.contains("554")
                || lower.contains("5.1.")
                || lower.contains("permanent")
                || lower.contains("mailbox unavailable")
                || lower.contains("user unknown")
                || lower.contains("rejected")
            {
                return DeliveryFailure::Permanent("delivery_refused");
            }
            // Known temporary 4xx or pre-handoff connect errors can retry safely.
            if lower.contains("421")
                || lower.contains("450")
                || lower.contains("451")
                || lower.contains("452")
                || lower.contains("temporarily")
                || lower.contains("try again")
                || lower.contains("connection refused")
                || lower.contains("dns")
                || lower.contains("lookup")
                || lower.contains("resolve")
            {
                return DeliveryFailure::Temporary;
            }
            // Timeout / EOF / broken pipe / unknown relay response: acceptance is uncertain.
            DeliveryFailure::Ambiguous
        }
    }
}

pub(crate) struct InviteJob {
    pub mailer: Arc<Mailer>,
    pub templates: Arc<bilibi_templates::Templates>,
    pub settings: Arc<Settings>,
    pub directory: Arc<PrincipalDirectory>,
    pub changes: tokio::sync::broadcast::Sender<bilibi_ui::page::Change>,
}
impl Handler for InviteJob {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            match self.run(db, execution, &args).await {
                Ok(true) => Outcome::Completed,
                Ok(false) => Outcome::Retry("invite_delivery_failed"),
                Err(Error::Forbidden | Error::NotFound | Error::Unauthorized) => {
                    Outcome::Cancel("invite_refused")
                }
                Err(error) => {
                    bilibi_module_registry::server_log!(
                        Error,
                        "error: activity invitations: {error}"
                    );
                    Outcome::Retry("invite_failed")
                }
            }
        })
    }
}

struct SendSnapshot {
    id: i64,
    activity_id: i64,
    requested_at: Timestamp,
    subject: String,
    body: String,
    reply_to_name: Option<String>,
    reply_to_email: Option<String>,
    join_url: Option<String>,
    fingerprint: String,
}

struct QueuedAttempt {
    id: i64,
    guest_id: i64,
    target_person_id: Option<i64>,
    target_email: String,
    message_id: Option<String>,
}

impl InviteJob {
    async fn run(&self, db: &mut Db, execution: &Execution, args: &Value) -> Result<bool> {
        let scope = execution.scope().ok_or(Error::Unauthorized)?.clone();
        if let Some(send_id) = args.get("send_id").and_then(Value::as_i64) {
            return self.run_send(db, execution, &scope, send_id).await;
        }
        // Legacy pre-017 jobs without an approved snapshot settle unsent rows
        // cleanly without sending unreviewed content.
        let id = args["activity_id"].as_i64().ok_or(Error::Invalid)?;
        let invited_at: Timestamp = args["invited_at"]
            .as_str()
            .and_then(|at| at.parse().ok())
            .ok_or(Error::Invalid)?;
        let client = db.get_mut().await?;
        settle_completed(&mut *client, execution, &scope, id, invited_at).await?;
        Ok(true)
    }

    async fn mark_all_skipped(
        &self,
        db: &mut Db,
        execution: &Execution,
        scope: &Scope,
        send: &SendSnapshot,
        reason: &'static str,
    ) -> Result<()> {
        let tenant = scope.tenant();
        let send_id = send.id;
        let activity_id = send.activity_id;
        let client = db.get_mut().await?;
        let mut tx = execution
            .begin(&mut *client, "core.activity.invite")
            .await?;
        tx.mutate(move |sql| {
            Box::pin(async move {
                let rows = sql
                    .query(
                        "UPDATE core_activity_invitation_attempts
                         SET status='skipped', reason=$3, settled_at=now()
                         WHERE tenant_id=$1 AND send_id=$2 AND channel='email' AND status='queued'
                         RETURNING guest_id",
                        &[&tenant, &send_id, &reason],
                    )
                    .await?;
                let changes = rows
                    .iter()
                    .map(|row| Change {
                        kind: GUEST_RECORD.into(),
                        id: row.get(0),
                        old: json!({"activity_id": activity_id, "send_id": send_id, "invitation_status": "queued"}),
                        new: json!({"activity_id": activity_id, "send_id": send_id, "invitation_status": "skipped", "reason": reason}),
                    })
                    .collect();
                Ok(((), changes))
            })
        })
        .await?;
        clear_unsent(&mut tx, scope, activity_id, send.requested_at).await?;
        tx.commit().await?;
        let _ = self
            .changes
            .send(bilibi_ui::page::Change { tenant, user: None });
        Ok(())
    }

    async fn settle_attempt(
        &self,
        db: &mut Db,
        execution: &Execution,
        scope: &Scope,
        send: &SendSnapshot,
        attempt: &QueuedAttempt,
        status: &'static str,
        reason: &'static str,
    ) -> Result<()> {
        let tenant = scope.tenant();
        let attempt_id = attempt.id;
        let guest_id = attempt.guest_id;
        let activity_id = send.activity_id;
        let send_id = send.id;
        let client = db.get_mut().await?;
        let mut tx = execution
            .begin(&mut *client, "core.activity.invite")
            .await?;
        tx.mutate(move |sql| {
            Box::pin(async move {
                let rows = sql
                    .query(
                        "UPDATE core_activity_invitation_attempts
                         SET status=$3, reason=$4, settled_at=CASE WHEN $3 IN ('skipped','failed') THEN now() ELSE settled_at END
                         WHERE tenant_id=$1 AND id=$2 AND status IN ('queued', 'unconfirmed')
                         RETURNING id",
                        &[&tenant, &attempt_id, &status, &reason],
                    )
                    .await?;
                let changes = rows
                    .iter()
                    .map(|_| Change {
                        kind: GUEST_RECORD.into(),
                        id: guest_id,
                        old: json!({"activity_id": activity_id, "send_id": send_id}),
                        new: json!({"activity_id": activity_id, "send_id": send_id, "invitation_status": status, "reason": reason}),
                    })
                    .collect();
                Ok(((), changes))
            })
        })
        .await?;
        tx.commit().await?;
        let _ = self
            .changes
            .send(bilibi_ui::page::Change { tenant, user: None });
        Ok(())
    }

    async fn run_send(
        &self,
        db: &mut Db,
        execution: &Execution,
        scope: &Scope,
        send_id: i64,
    ) -> Result<bool> {
        let (send, attempts) = {
            let client = db.get().await?;
            let Some(row) = client
                .query_opt(
                    "SELECT id, activity_id, requested_at, subject, body, reply_to_name, reply_to_email, join_url, fingerprint
                     FROM core_activity_invitation_sends
                     WHERE tenant_id=$1 AND id=$2",
                    &[&scope.tenant(), &send_id],
                )
                .await?
            else {
                return Ok(true);
            };
            let send = SendSnapshot {
                id: row.get(0),
                activity_id: row.get(1),
                requested_at: time(Some(row.get(2)))?.ok_or(Error::Internal)?,
                subject: row.get(3),
                body: row.get(4),
                reply_to_name: row.get(5),
                reply_to_email: row.get(6),
                join_url: row.get(7),
                fingerprint: row.get(8),
            };
            let rows = client
                .query(
                    "SELECT id, guest_id, target_person_id, target_email, message_id
                     FROM core_activity_invitation_attempts
                     WHERE tenant_id=$1 AND send_id=$2 AND channel='email' AND status='queued'
                     ORDER BY id",
                    &[&scope.tenant(), &send_id],
                )
                .await?;
            let mut attempts = Vec::with_capacity(rows.len());
            for row in rows {
                let Some(email) = row.get::<_, Option<String>>(3) else {
                    continue;
                };
                attempts.push(QueuedAttempt {
                    id: row.get(0),
                    guest_id: row.get(1),
                    target_person_id: row.get(2),
                    target_email: email,
                    message_id: row.get(4),
                });
            }
            (send, attempts)
        };

        if attempts.is_empty() {
            return Ok(true);
        }

        // Recheck sender's live rights and activity standing before any send.
        let activity = {
            let client = db.get().await?;
            let activity = store::get(&**client, scope, send.activity_id).await?;
            if !store::may_edit(&**client, scope, &activity).await? {
                return Err(Error::Forbidden);
            }
            activity
        };

        if activity.is_closed() {
            self.mark_all_skipped(db, execution, scope, &send, "activity_closed")
                .await?;
            return Ok(true);
        }
        if activity.starts_at.is_none_or(|at| at <= Timestamp::now()) {
            self.mark_all_skipped(db, execution, scope, &send, "activity_past")
                .await?;
            return Ok(true);
        }

        // Recompute live message + reply-to fingerprint; never send if details changed.
        let live_msg = {
            let client = db.get().await?;
            render_message(
                &self.settings,
                &self.directory,
                &self.templates,
                &**client,
                scope,
                &activity,
            )
            .await?
        };
        if live_msg.fingerprint != send.fingerprint {
            self.mark_all_skipped(db, execution, scope, &send, "details_changed")
                .await?;
            return Ok(true);
        }

        let reply_to = send
            .reply_to_email
            .as_deref()
            .and_then(|email| Address::new(send.reply_to_name.as_deref(), email).ok());

        let mut retry_needed = false;
        let mut unsettled_guest = false;

        for attempt in &attempts {
            // Re-read live guest row and live contact address before claiming.
            let check = {
                let client = db.get().await?;
                let guest_row = client
                    .query_opt(
                        "SELECT guest_person_id, guest_email, response
                         FROM core_activity_guests
                         WHERE tenant_id=$1 AND activity_id=$2 AND id=$3 AND guest_user_id IS NULL",
                        &[&scope.tenant(), &send.activity_id, &attempt.guest_id],
                    )
                    .await?;
                match guest_row {
                    None => Err("guest_removed"),
                    Some(row) => {
                        let response: String = row.get(2);
                        if response == "declined" {
                            Err("declined")
                        } else {
                            let person = row
                                .get::<_, Option<i64>>(0)
                                .and_then(|p| PersonId::new(p).ok());
                            let addr: Option<String> = row.get(1);
                            let live_email = match (person, addr) {
                                (Some(person), _) => person_email(&**client, scope, person).await?,
                                (None, addr) => addr,
                            };
                            match live_email.and_then(|e| Address::new(None, &e).ok()) {
                                None => Err("no_email"),
                                Some(to)
                                    if !to.email.eq_ignore_ascii_case(&attempt.target_email) =>
                                {
                                    Err("address_changed")
                                }
                                Some(to) => Ok((person, to)),
                            }
                        }
                    }
                }
            };

            let (person, to) = match check {
                Ok(pair) => pair,
                Err(reason) => {
                    self.settle_attempt(db, execution, scope, &send, attempt, "skipped", reason)
                        .await?;
                    unsettled_guest = true;
                    continue;
                }
            };

            let invitee = Invitee {
                person: person
                    .or_else(|| attempt.target_person_id.and_then(|p| PersonId::new(p).ok())),
                email: to.email.clone(),
            };
            let key = format!("core.activity.invite:{}:{}", attempt.guest_id, send.id);
            {
                let client = db.get_mut().await?;
                if !allowed(
                    execution,
                    &mut *client,
                    scope,
                    &invitee,
                    &key,
                    attempt.guest_id,
                )
                .await?
                {
                    self.settle_attempt(
                        db,
                        execution,
                        scope,
                        &send,
                        attempt,
                        "skipped",
                        "contact_blocked",
                    )
                    .await?;
                    unsettled_guest = true;
                    continue;
                }
            }

            // Claim attempt ONCE (`queued` -> `unconfirmed`) BEFORE network I/O.
            let claimed = {
                let tenant = scope.tenant();
                let attempt_id = attempt.id;
                let guest_id = attempt.guest_id;
                let activity_id = send.activity_id;
                let client = db.get_mut().await?;
                let mut tx = execution
                    .begin(&mut *client, "core.activity.invite")
                    .await?;
                let claimed = tx
                    .mutate(move |sql| {
                        Box::pin(async move {
                            let rows = sql
                                .query(
                                    "UPDATE core_activity_invitation_attempts
                                     SET status='unconfirmed', attempted_at=now()
                                     WHERE tenant_id=$1 AND id=$2 AND status='queued'
                                     RETURNING id",
                                    &[&tenant, &attempt_id],
                                )
                                .await?;
                            let changes = rows
                                .iter()
                                .map(|_| Change {
                                    kind: GUEST_RECORD.into(),
                                    id: guest_id,
                                    old: json!({"activity_id": activity_id, "invitation_status": "queued"}),
                                    new: json!({"activity_id": activity_id, "invitation_status": "unconfirmed", "attempt_id": attempt_id}),
                                })
                                .collect::<Vec<_>>();
                            Ok((!changes.is_empty(), changes))
                        })
                    })
                    .await?;
                if claimed {
                    tx.commit().await?;
                    let _ = self
                        .changes
                        .send(bilibi_ui::page::Change { tenant, user: None });
                } else {
                    tx.rollback().await?;
                }
                claimed
            };
            if !claimed {
                continue;
            }

            // Send the approved snapshot through base/mail with stable Message-ID
            // and X-Bilibi-Reference for bounce tracking.
            let mut message = Message::text(to.clone(), send.subject.clone(), send.body.clone());
            message.reply_to = reply_to.clone();
            message.message_id = attempt.message_id.clone();
            message.extra_headers.push((
                REFERENCE_HEADER.to_owned(),
                reference(REFERENCE_KIND, &attempt.id.to_string()),
            ));

            match self
                .mailer
                .deliver_linked_for(db, scope.tenant(), &message, send.join_url.as_deref())
                .await
            {
                Ok(sent) => {
                    let accepted_at = Timestamp::now();
                    let tenant = scope.tenant();
                    let attempt_id = attempt.id;
                    let guest_id = attempt.guest_id;
                    let activity_id = send.activity_id;
                    let requested_at = send.requested_at;
                    let sent_email = to.email.to_ascii_lowercase();
                    let msg_id = sent.message_id;
                    let client = db.get_mut().await?;
                    let mut tx = execution
                        .begin(&mut *client, "core.activity.invite")
                        .await?;
                    tx.mutate(move |sql| {
                        Box::pin(async move {
                            sql.execute(
                                "UPDATE core_activity_invitation_attempts
                                 SET status='sent', reason=NULL, message_id=$3, settled_at=$4
                                 WHERE tenant_id=$1 AND id=$2",
                                &[&tenant, &attempt_id, &msg_id, &system(Some(accepted_at))],
                            )
                            .await?;
                            let rows = sql
                                .query(
                                    "UPDATE core_activity_guests
                                     SET invite_sent_at=$5, invite_sent_for_at=$4,
                                         invite_sent_email=$6,
                                         invited_at=greatest(invited_at, $4)
                                     WHERE tenant_id=$1 AND activity_id=$2 AND id=$3 AND guest_user_id IS NULL
                                       AND (invite_sent_for_at IS NULL OR invite_sent_for_at < $4)
                                     RETURNING id",
                                    &[
                                        &tenant,
                                        &activity_id,
                                        &guest_id,
                                        &system(Some(requested_at)),
                                        &system(Some(accepted_at)),
                                        &sent_email,
                                    ],
                                )
                                .await?;
                            let changes = rows
                                .iter()
                                .map(|row| Change {
                                    kind: GUEST_RECORD.into(),
                                    id: row.get(0),
                                    old: json!({"activity_id": activity_id, "invite_sent": false}),
                                    new: json!({"activity_id": activity_id, "invite_sent": true, "send_id": send_id, "invite_sent_for_at": requested_at.to_string()}),
                                })
                                .collect();
                            Ok(((), changes))
                        })
                    })
                    .await?;
                    tx.commit().await?;
                    let _ = self
                        .changes
                        .send(bilibi_ui::page::Change { tenant, user: None });
                }
                Err(error) => {
                    bilibi_module_registry::server_log!(
                        Error,
                        "error: core/activity could not deliver an invitation (job {}, attempt {})",
                        execution.job_id,
                        attempt.id
                    );
                    match classify_mail_error(&error) {
                        DeliveryFailure::Temporary => {
                            self.settle_attempt(
                                db,
                                execution,
                                scope,
                                &send,
                                attempt,
                                "queued",
                                "temporary_delivery_failure",
                            )
                            .await?;
                            retry_needed = true;
                        }
                        DeliveryFailure::Permanent(reason) => {
                            self.settle_attempt(
                                db, execution, scope, &send, attempt, "failed", reason,
                            )
                            .await?;
                            unsettled_guest = true;
                        }
                        DeliveryFailure::Ambiguous => {
                            self.settle_attempt(
                                db,
                                execution,
                                scope,
                                &send,
                                attempt,
                                "unconfirmed",
                                "delivery_unconfirmed",
                            )
                            .await?;
                        }
                    }
                }
            }
        }

        if !retry_needed && unsettled_guest {
            let client = db.get_mut().await?;
            settle_completed(
                &mut *client,
                execution,
                scope,
                send.activity_id,
                send.requested_at,
            )
            .await?;
            let _ = self.changes.send(bilibi_ui::page::Change {
                tenant: scope.tenant(),
                user: None,
            });
        }
        Ok(!retry_needed)
    }
}

/// How the acting account is named to a guest, as the principal directory
/// ranks it for them.
pub(crate) async fn sender_label(
    directory: &PrincipalDirectory,
    client: &dyn ReadClient,
    scope: &Scope,
) -> Result<String> {
    let me = PrincipalRef::new(PrincipalKind::User, scope.user()).map_err(|_| Error::Internal)?;
    let ranked = directory
        .rank(&store::Directory(client), scope, &[me], &Query::default())
        .await
        .map_err(|_| Error::Internal)?;
    Ok(ranked.label(me))
}

/// Asks every contributed gate, each in a transaction of its own under `key`,
/// whether `invitee` may be emailed now. One refusal says no. A question a
/// gate will not answer (an address it cannot take, a sender it refuses) is
/// a no, said in the log without the address; any other error stops the job
/// so it is tried again.
pub(crate) async fn allowed(
    execution: &Execution,
    client: &mut tokio_postgres::Client,
    scope: &Scope,
    invitee: &Invitee,
    key: &str,
    guest: i64,
) -> Result<bool> {
    for gate in gates() {
        let mut tx = execution.begin(client, "core.activity.invite").await?;
        match (gate.allow)(&mut tx, scope, invitee, key).await {
            Ok(true) => tx.commit().await?,
            Ok(false) => {
                tx.commit().await?;
                return Ok(false);
            }
            Err(error @ (Error::Invalid | Error::Forbidden | Error::NotFound)) => {
                tx.rollback().await?;
                bilibi_module_registry::server_log!(
                    Error,
                    "error: an invitation gate did not answer (job {}, guest {guest}): {error}",
                    execution.job_id
                );
                return Ok(false);
            }
            Err(error) => {
                tx.rollback().await?;
                return Err(error);
            }
        }
    }
    Ok(true)
}
