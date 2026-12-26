//! Invitations: Send invites tells account guests in the bell in its own
//! transaction and queues this worker (`core/activity-invites`), which runs as
//! the sender and emails each guest without an account once per Send invites:
//! the address, or the person's email as Core Person lets the sender read it.
//!
//! Before each message every contributed [`InvitationGate`] is asked, in a
//! transaction of its own, whether this person or address may be emailed now
//! (a Domain's consent check). One refusal skips the guest. A guest's
//! `invite_sent_at` is stamped after its message has gone, so a retried job
//! skips it; a crash between the two sends it once more (at least once).
//! A job that ends without finishing puts `invited_at` on the guests it had
//! not emailed back to their last sent invitation (empty if none), so none is
//! left waiting and Send invites can run again.
//! README, Invitations.
use crate::contributions::{MAIL_MONITOR, MAIL_SETTLE};
use crate::model::email_shape;
use crate::store::{self, system};
use crate::{Activity, GuestRow, GUEST_RECORD, MANAGE};
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_datetime::{DisplayContext, Format, Mode, Precision};
use bilibi_mail::{Address, Mailer, Message};
use bilibi_module_registry::{Consumer, Contribution, Entry, Provenance};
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
use std::{collections::HashMap, future::Future, pin::Pin, sync::Arc};

/// The registry Domains contribute an [`InvitationGate`] to.
pub const INVITATION_GATES: &str = "core/activity.invitation_gates";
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

/// `{activity_id, invited_at}` and nothing else.
fn arguments(args: Value) -> Result<Value> {
    let object = args.as_object().ok_or(Error::Invalid)?;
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

/// Queue's ending hook for [`WORKER`]: each guest this job had still to email
/// is back to the invitation last sent to them, or not invited. A later Send
/// invites, a removed guest or a deleted activity leaves nothing waiting.
pub(crate) struct InvitesEnded;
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
            let id = job.args["activity_id"].as_i64().ok_or(Error::Invalid)?;
            let invited_at: Timestamp = job.args["invited_at"]
                .as_str()
                .and_then(|at| at.parse().ok())
                .ok_or(Error::Invalid)?;
            clear_unsent(tx, scope, id, invited_at).await
        })
    }
}

/// A completed job can also leave guests unsent (for example, a contact
/// gate declined). Only settle this request, never a later resend.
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
    // A company the sender can no longer prove (archived since) falls back
    // to the default zone rather than stopping the message.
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

pub(crate) struct InviteJob {
    pub mailer: Arc<Mailer>,
    pub locales: Arc<bilibi_locale::Locales>,
    pub templates: Arc<bilibi_templates::Templates>,
    pub settings: Arc<Settings>,
    pub directory: Arc<PrincipalDirectory>,
    pub authentication: Arc<Authentication>,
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
                // The sender may no longer see the activity, or is gone.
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
impl InviteJob {
    /// `Ok(false)` when a message could not be delivered and the job should
    /// try the guests still unsent again.
    async fn run(&self, db: &mut Db, execution: &Execution, args: &Value) -> Result<bool> {
        let scope = execution.scope().ok_or(Error::Unauthorized)?.clone();
        let id = args["activity_id"].as_i64().ok_or(Error::Invalid)?;
        let invited_at: Timestamp = args["invited_at"]
            .as_str()
            .and_then(|at| at.parse().ok())
            .ok_or(Error::Invalid)?;
        let client = db.get_mut().await?;
        // Read as the sender: an activity they can no longer see is not sent.
        let activity = store::get(&**client, &scope, id).await?;
        if activity.is_closed() {
            settle_completed(&mut *client, execution, &scope, id, invited_at).await?;
            return Ok(true);
        }
        let targets = client
            .query(
                &format!(
                    "SELECT g.id,g.guest_person_id,g.guest_email FROM core_activity_guests g
                     WHERE g.tenant_id=$1 AND g.activity_id=$2 AND g.invited_at=$3 AND g.guest_user_id IS NULL
                       AND {UNSENT_GUEST}
                     ORDER BY g.id"
                ),
                &[&scope.tenant(), &id, &system(Some(invited_at))],
            )
            .await?;
        if targets.is_empty() {
            return Ok(true);
        }
        let when = when(&self.settings, &**client, &scope, &activity).await?;
        let sender = self.sender(&**client, &scope).await?;
        // Replies go to the sender's own address, when their account has a
        // usable one; otherwise to the installation sender.
        let reply_to = self
            .authentication
            .authenticate(&**client, scope.tenant(), scope.user(), String::new())
            .await
            .ok()
            .and_then(|account| Address::new(Some(&sender), &account.email).ok());
        let locale = self
            .locales
            .resolve_global(&**client, &scope, None)
            .await?
            .locale;
        let (subject, body) = crate::wording::guest_mail(
            &self.templates,
            &**client,
            (&scope, locale),
            crate::wording::INVITATION,
            (&activity, &sender, &when),
            true,
        )
        .await?;
        let mut delivered = true;
        let mut skipped = false;
        for row in &targets {
            // Taken again each turn: the mail below returns the connection
            // while the relay works (ADR 38).
            let client = db.get_mut().await?;
            let guest: i64 = row.get(0);
            let person = row
                .get::<_, Option<i64>>(1)
                .and_then(|p| PersonId::new(p).ok());
            let address: Option<String> = row.get(2);
            let email = match (person, address) {
                (Some(person), _) => person_email(&**client, &scope, person).await?,
                (None, address) => address,
            };
            let Some(to) = email.and_then(|email| Address::new(None, &email).ok()) else {
                skipped = true;
                continue;
            };
            let invitee = Invitee {
                person,
                email: to.email.clone(),
            };
            // Each gate answers in its own transaction under a key a retry of
            // this invitation reuses.
            let key = format!(
                "core.activity.invite:{guest}:{}",
                invited_at.as_microsecond()
            );
            if !allowed(execution, &mut *client, &scope, &invitee, &key, guest).await? {
                skipped = true;
                continue;
            }
            let mut message = Message::text(to, subject.clone(), body.clone());
            message.reply_to = reply_to.clone();
            if self
                .mailer
                .deliver_linked_for(db, scope.tenant(), &message, activity.join_url.as_deref())
                .await
                .is_err()
            {
                // The transport's detail may name the address; the job's
                // failure code is enough for the operator's board.
                bilibi_module_registry::server_log!(
                    Error,
                    "error: core/activity could not deliver an invitation (job {})",
                    execution.job_id
                );
                delivered = false;
                continue;
            }
            let accepted_at = Timestamp::now();
            let client = db.get_mut().await?;
            let mut tx = execution
                .begin(&mut *client, "core.activity.invite")
                .await?;
            let tenant = scope.tenant();
            tx.mutate(move |sql| {
                Box::pin(async move {
                    let rows = sql
                        .query(
                            "UPDATE core_activity_guests
                             SET invite_sent_at=$5, invite_sent_for_at=$4,
                                 invited_at=greatest(invited_at, $4)
                             WHERE tenant_id=$1 AND activity_id=$2 AND id=$3 AND guest_user_id IS NULL
                               AND (invite_sent_for_at IS NULL OR invite_sent_for_at < $4)
                             RETURNING id",
                            &[&tenant, &id, &guest, &system(Some(invited_at)), &system(Some(accepted_at))],
                        )
                        .await?;
                    let changes = rows
                        .iter()
                        .map(|row| Change {
                            kind: GUEST_RECORD.into(),
                            id: row.get(0),
                            old: json!({"activity_id": id, "invite_sent": false}),
                            new: json!({"activity_id": id, "invite_sent": true, "invite_sent_for_at": invited_at.to_string()}),
                        })
                        .collect();
                    Ok(((), changes))
                })
            })
            .await?;
            tx.commit().await?;
        }
        if delivered && skipped {
            let client = db.get_mut().await?;
            settle_completed(&mut *client, execution, &scope, id, invited_at).await?;
        }
        Ok(delivered)
    }
    async fn sender(&self, client: &dyn ReadClient, scope: &Scope) -> Result<String> {
        sender_label(&self.directory, client, scope).await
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
