//! Selective, reviewed and fingerprinted Activity invitations.
//!
//! Prepares the exact rendered invitation message and per-recipient fingerprint
//! before sending, verifies the reviewed binding under lock at save time,
//! stores the approved snapshot privately in `core_activity_invitation_sends`
//! and `core_activity_invitation_attempts`, and enqueues only `{send_id}`.
use crate::invitations::{guest_emails, may_ask, sender_label, when, WORKER};
use crate::store::{self, guest_row, system, time, Store, GUEST_COLUMNS};
use crate::{Activity, FieldError, GuestRow, WriteError, WriteResult, GUEST_RECORD};
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_mail::Address;
use bilibi_tenancy::{ReadClient, Scope};
use jiff::Timestamp;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use tokio_postgres::Row;
use uuid::Uuid;

/// Delivery channel for an invitation attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InviteChannel {
    Email,
    Bell,
}

impl InviteChannel {
    pub fn code(self) -> &'static str {
        match self {
            Self::Email => "email",
            Self::Bell => "bell",
        }
    }

    pub fn parse(code: &str) -> Option<Self> {
        match code {
            "email" => Some(Self::Email),
            "bell" => Some(Self::Bell),
            _ => None,
        }
    }
}

/// Persisted status of one per-guest invitation attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttemptStatus {
    Queued,
    Unconfirmed,
    Sent,
    Skipped,
    Failed,
    Bounced,
}

impl AttemptStatus {
    pub fn code(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Unconfirmed => "unconfirmed",
            Self::Sent => "sent",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
            Self::Bounced => "bounced",
        }
    }

    pub fn parse(code: &str) -> Option<Self> {
        match code {
            "queued" => Some(Self::Queued),
            "unconfirmed" => Some(Self::Unconfirmed),
            "sent" => Some(Self::Sent),
            "skipped" => Some(Self::Skipped),
            "failed" => Some(Self::Failed),
            "bounced" => Some(Self::Bounced),
            _ => None,
        }
    }
}

/// One persisted invitation attempt for one guest inside one send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InviteAttempt {
    pub id: i64,
    pub send_id: i64,
    pub activity_id: i64,
    pub guest_id: i64,
    pub channel: InviteChannel,
    pub target_user_id: Option<i64>,
    pub target_person_id: Option<i64>,
    pub target_email: Option<String>,
    pub fingerprint: String,
    pub status: AttemptStatus,
    pub reason: Option<String>,
    pub message_id: Option<String>,
    pub attempted_at: Option<Timestamp>,
    pub settled_at: Option<Timestamp>,
    pub created_at: Timestamp,
}

/// One send record with all of its per-guest attempts.
#[derive(Clone, Debug)]
pub struct InvitationSend {
    pub id: i64,
    pub activity_id: i64,
    pub sender_user_id: i64,
    pub requested_at: Timestamp,
    pub subject: String,
    pub when_text: String,
    pub reply_to_email: Option<String>,
    pub attempts: Vec<InviteAttempt>,
}

/// Exact invitation message prepared for review and snapshotted on commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InviteMessage {
    pub subject: String,
    pub body: String,
    pub when_text: String,
    pub location: Option<String>,
    pub join_url: Option<String>,
    pub description: Option<String>,
    pub reply_to_name: Option<String>,
    pub reply_to_email: Option<String>,
    pub fingerprint: String,
}

/// One guest row evaluated for an invitation review.
#[derive(Clone, Debug)]
pub struct PreparedGuest {
    pub guest: GuestRow,
    pub channel: InviteChannel,
    pub email: Option<String>,
    pub fingerprint: Option<String>,
    pub eligible: bool,
    pub default_selected: bool,
    pub skip_reason: Option<&'static str>,
    pub latest_attempt: Option<InviteAttempt>,
}

/// Prepared invitation review returned by `prepare_invites`.
#[derive(Clone, Debug)]
pub struct PreparedInvites {
    pub activity: Activity,
    pub message: InviteMessage,
    pub guests: Vec<PreparedGuest>,
    pub email_planned: usize,
    pub bell_planned: usize,
    pub skipped_guest_ids: Vec<i64>,
    pub reviewed: Vec<ReviewedRecipient>,
}

/// One reviewed recipient fingerprint bound from preview to commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewedRecipient {
    pub guest_id: i64,
    pub fingerprint: String,
}

/// Optional selection and reviewed fingerprint binding for `send_invites`.
#[derive(Clone, Debug, Default)]
pub struct SendInvitesInput {
    /// Specific guest IDs to include. When `None`, selects eligible new or
    /// affected guests (excluding sender, declined guests and unchanged
    /// previously sent recipients).
    pub guest_ids: Option<Vec<i64>>,
    /// Per-recipient fingerprints captured during review. When present, commit
    /// recomputes under lock and refuses with `WriteError::Stale` if anything
    /// changed.
    pub reviewed: Option<Vec<ReviewedRecipient>>,
}

/// Result of previewing or committing `send_invites`.
#[derive(Clone, Debug)]
pub struct Invites {
    pub send_id: Option<i64>,
    pub activity: Activity,
    pub message: InviteMessage,
    pub guests: Vec<GuestRow>,
    pub attempts: Vec<InviteAttempt>,
    pub skipped: Vec<i64>,
    pub emailable: usize,
    pub bell_count: usize,
    pub reviewed: Vec<ReviewedRecipient>,
}

/// Deterministic SHA-256 fingerprint of the rendered message and reply address.
pub(crate) fn message_fingerprint(
    activity: &Activity,
    subject: &str,
    body: &str,
    when_text: &str,
    reply_to: Option<&Address>,
) -> String {
    let payload = json!({
        "v": 1,
        "activity_id": activity.id,
        "starts_at": activity.starts_at.map(|t| t.to_string()),
        "ends_at": activity.ends_at.map(|t| t.to_string()),
        "title": activity.title,
        "location": activity.location,
        "join_url": activity.join_url,
        "description": activity.description,
        "when": when_text,
        "subject": subject,
        "body": body,
        "reply_to_name": reply_to.and_then(|a| a.name.as_deref()),
        "reply_to_email": reply_to.map(|a| a.email.to_ascii_lowercase()),
    });
    hex_sha256(payload.to_string().as_bytes())
}

/// Deterministic SHA-256 fingerprint binding one guest, destination and message.
pub(crate) fn recipient_fingerprint(
    message_fp: &str,
    guest_id: i64,
    channel: InviteChannel,
    user_id: Option<i64>,
    person_id: Option<i64>,
    email: Option<&str>,
) -> String {
    let payload = json!({
        "v": 1,
        "message": message_fp,
        "guest_id": guest_id,
        "channel": channel.code(),
        "user_id": user_id,
        "person_id": person_id,
        "email": email.map(str::to_ascii_lowercase),
    });
    hex_sha256(payload.to_string().as_bytes())
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Builds the exact invitation message, reply address and fingerprint for
/// `activity` as `scope` (shared by preview, commit and dispatch verification).
pub(crate) async fn render_message(
    settings: &bilibi_settings::Settings,
    directory: &bilibi_principal_directory::PrincipalDirectory,
    templates: &bilibi_templates::Templates,
    client: &dyn ReadClient,
    scope: &Scope,
    activity: &Activity,
) -> Result<InviteMessage> {
    let when_text = when(settings, client, scope, activity).await?;
    let sender = sender_label(directory, client, scope).await?;
    let reply_to = (!scope.email.is_empty())
        .then(|| Address::new(Some(&sender), &scope.email).ok())
        .flatten();
    let locale = match settings
        .get(
            client,
            scope,
            bilibi_settings::Target::Global,
            bilibi_locale::LOCALE_KEY,
        )
        .await
    {
        Ok(resolved) => resolved
            .value
            .as_str()
            .and_then(bilibi_locale::normalize)
            .unwrap_or(bilibi_locale::FALLBACK),
        Err(Error::NotFound | Error::Forbidden) => bilibi_locale::FALLBACK,
        Err(error) => return Err(error),
    };
    let (subject, body) = crate::wording::guest_mail(
        templates,
        client,
        (scope, locale),
        crate::wording::INVITATION,
        (activity, &sender, &when_text),
        true,
    )
    .await?;
    let fingerprint = message_fingerprint(activity, &subject, &body, &when_text, reply_to.as_ref());
    Ok(InviteMessage {
        subject,
        body,
        when_text,
        location: activity.location.clone(),
        join_url: activity.join_url.clone(),
        description: activity.description.clone(),
        reply_to_name: reply_to.as_ref().and_then(|a| a.name.clone()),
        reply_to_email: reply_to.map(|a| a.email),
        fingerprint,
    })
}

pub(crate) fn attempt_from_row(row: &Row) -> Result<InviteAttempt> {
    Ok(InviteAttempt {
        id: row.get("id"),
        send_id: row.get("send_id"),
        activity_id: row.get("activity_id"),
        guest_id: row.get("guest_id"),
        channel: InviteChannel::parse(row.get("channel")).ok_or(Error::Internal)?,
        target_user_id: row.get("target_user_id"),
        target_person_id: row.get("target_person_id"),
        target_email: row.get("target_email"),
        fingerprint: row.get("fingerprint"),
        status: AttemptStatus::parse(row.get("status")).ok_or(Error::Internal)?,
        reason: row.get("reason"),
        message_id: row.get("message_id"),
        attempted_at: time(row.get("attempted_at"))?,
        settled_at: time(row.get("settled_at"))?,
        created_at: time(Some(row.get("created_at")))?.ok_or(Error::Internal)?,
    })
}

const ATTEMPT_COLUMNS: &str = "id,send_id,activity_id,guest_id,channel,target_user_id,target_person_id,target_email,fingerprint,status,reason,message_id,attempted_at,settled_at,created_at";

/// Latest recorded invitation attempt per guest for `activity_id`.
pub(crate) async fn latest_attempts_on(
    client: &dyn ReadClient,
    scope: &Scope,
    activity_id: i64,
) -> Result<HashMap<i64, InviteAttempt>> {
    let rows = client
        .query(
            &format!(
                "SELECT DISTINCT ON (guest_id) {ATTEMPT_COLUMNS}
                 FROM core_activity_invitation_attempts
                 WHERE tenant_id=$1 AND activity_id=$2
                 ORDER BY guest_id, id DESC"
            ),
            &[&scope.tenant(), &activity_id],
        )
        .await?;
    let mut map = HashMap::with_capacity(rows.len());
    for row in &rows {
        let attempt = attempt_from_row(row)?;
        map.insert(attempt.guest_id, attempt);
    }
    Ok(map)
}

/// Reads one invitation send and every per-guest attempt belonging to it,
/// checking the caller may view the activity.
pub(crate) async fn send_by_id_on(
    client: &dyn ReadClient,
    scope: &Scope,
    send_id: i64,
) -> Result<InvitationSend> {
    let row = client
        .query_opt(
            "SELECT id,activity_id,sender_user_id,requested_at,subject,when_text,reply_to_email
             FROM core_activity_invitation_sends
             WHERE tenant_id=$1 AND id=$2",
            &[&scope.tenant(), &send_id],
        )
        .await?
        .ok_or(Error::NotFound)?;
    let activity_id: i64 = row.get("activity_id");
    // Enforce normal activity read visibility before returning send details.
    store::get(client, scope, activity_id).await?;
    let attempts = client
        .query(
            &format!(
                "SELECT {ATTEMPT_COLUMNS}
                 FROM core_activity_invitation_attempts
                 WHERE tenant_id=$1 AND send_id=$2
                 ORDER BY id"
            ),
            &[&scope.tenant(), &send_id],
        )
        .await?
        .iter()
        .map(attempt_from_row)
        .collect::<Result<Vec<_>>>()?;
    Ok(InvitationSend {
        id: row.get("id"),
        activity_id,
        sender_user_id: row.get("sender_user_id"),
        requested_at: time(Some(row.get("requested_at")))?.ok_or(Error::Internal)?,
        subject: row.get("subject"),
        when_text: row.get("when_text"),
        reply_to_email: row.get("reply_to_email"),
        attempts,
    })
}

fn check_invitable_activity(activity: &Activity) -> WriteResult<()> {
    if !activity.shape().timed() {
        return Err(WriteError::Invalid(vec![FieldError::new(
            "id",
            "is not a call or meeting; only those have invitations",
        )]));
    }
    if activity.is_closed() {
        return Err(WriteError::AlreadyClosed);
    }
    if activity.starts_at.is_none_or(|at| at <= Timestamp::now()) {
        return Err(WriteError::Invalid(vec![FieldError::new(
            "starts_at",
            "has passed; invitations are for a call or meeting still ahead",
        )]));
    }
    Ok(())
}

impl Store<'_> {
    /// Prepares the rendered invitation message and per-recipient eligibility,
    /// defaults and fingerprints for `id` (without writing).
    pub(crate) async fn prepare_invites(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        guest_ids: Option<&[i64]>,
    ) -> WriteResult<PreparedInvites> {
        let activity = store::editable_now(client, scope, id, false).await?;
        self.evaluate_invites(client, scope, activity, guest_ids)
            .await
    }

    async fn evaluate_invites(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        activity: Activity,
        requested_ids: Option<&[i64]>,
    ) -> WriteResult<PreparedInvites> {
        check_invitable_activity(&activity)?;
        let all_guests: Vec<GuestRow> = store::guests(client, scope, activity.id)
            .await?
            .into_iter()
            .filter(|g| g.user_id != Some(scope.user()))
            .collect();
        if all_guests.is_empty() {
            return Err(WriteError::Invalid(vec![FieldError::new(
                "guests",
                "has nobody to invite but you; add a guest first",
            )]));
        }

        let requested: Option<BTreeSet<i64>> = requested_ids.map(|ids| {
            let mut set = BTreeSet::new();
            for id in ids {
                if *id > 0 {
                    set.insert(*id);
                }
            }
            set
        });
        if let Some(ref set) = requested {
            if set.is_empty() {
                return Err(WriteError::Invalid(vec![FieldError::new(
                    "guest_ids",
                    "choose at least one guest to invite",
                )]));
            }
            let valid_ids: BTreeSet<i64> = all_guests.iter().map(|g| g.id).collect();
            for id in set {
                if !valid_ids.contains(id) {
                    return Err(WriteError::Invalid(vec![FieldError::new(
                        "guest_ids",
                        "names a guest that is not on this activity",
                    )]));
                }
            }
        }

        let emails = guest_emails(client, scope, &all_guests).await?;
        let accounts: Vec<i64> = all_guests.iter().filter_map(|g| g.user_id).collect();
        let eligible_accounts = self
            .notifications
            .eligible_on(client, scope, &accounts)
            .await?;
        let latest = latest_attempts_on(client, scope, activity.id).await?;
        let message = render_message(
            self.settings,
            self.directory,
            self.templates,
            client,
            scope,
            &activity,
        )
        .await?;

        let mut prepared = Vec::with_capacity(all_guests.len());
        let mut email_planned = 0usize;
        let mut bell_planned = 0usize;
        let mut skipped_guest_ids = Vec::new();
        let mut reviewed = Vec::new();

        for guest in all_guests {
            let in_selection = requested.as_ref().is_none_or(|set| set.contains(&guest.id));
            let latest_attempt = latest.get(&guest.id).cloned();
            let channel = if guest.user_id.is_some() {
                InviteChannel::Bell
            } else {
                InviteChannel::Email
            };
            let email = emails.get(&guest.id).cloned();

            let (eligible, skip_reason) = if guest.response == "declined" {
                (false, Some("declined"))
            } else {
                match guest.user_id {
                    Some(uid) if eligible_accounts.binary_search(&uid).is_ok() => (true, None),
                    Some(_) => (false, Some("ineligible_account")),
                    None if email.is_some() => (true, None),
                    None => (false, Some("no_email")),
                }
            };

            let fingerprint = eligible.then(|| {
                recipient_fingerprint(
                    &message.fingerprint,
                    guest.id,
                    channel,
                    guest.user_id,
                    guest.person.map(|p| p.get()),
                    email.as_deref(),
                )
            });

            let unchanged_sent = match (&latest_attempt, &fingerprint) {
                (Some(prev), Some(fp))
                    if prev.status == AttemptStatus::Sent && prev.fingerprint == *fp =>
                {
                    true
                }
                _ => false,
            };

            let default_selected = match &requested {
                Some(_) => in_selection && eligible,
                None => eligible && !unchanged_sent,
            };

            if in_selection {
                if default_selected {
                    match channel {
                        InviteChannel::Email => email_planned += 1,
                        InviteChannel::Bell => bell_planned += 1,
                    }
                    if let Some(fp) = &fingerprint {
                        reviewed.push(ReviewedRecipient {
                            guest_id: guest.id,
                            fingerprint: fp.clone(),
                        });
                    }
                } else if !eligible {
                    skipped_guest_ids.push(guest.id);
                }
            }

            prepared.push(PreparedGuest {
                guest,
                channel,
                email,
                fingerprint,
                eligible,
                default_selected,
                skip_reason: if eligible && unchanged_sent && requested.is_none() {
                    Some("already_sent")
                } else {
                    skip_reason
                },
                latest_attempt,
            });
        }

        if email_planned > 0 && !may_ask(client, scope).await? {
            return Err(WriteError::Forbidden);
        }

        Ok(PreparedInvites {
            activity,
            message,
            guests: prepared,
            email_planned,
            bell_planned,
            skipped_guest_ids,
            reviewed,
        })
    }

    pub(crate) async fn prepare_send_invites(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        id: i64,
        input: &SendInvitesInput,
    ) -> WriteResult<Invites> {
        let prepared = self
            .prepare_invites(client, scope, id, input.guest_ids.as_deref())
            .await?;
        let guests: Vec<GuestRow> = prepared
            .guests
            .iter()
            .filter(|g| g.default_selected)
            .map(|g| g.guest.clone())
            .collect();
        Ok(Invites {
            send_id: None,
            activity: prepared.activity,
            message: prepared.message,
            guests,
            attempts: Vec::new(),
            skipped: prepared.skipped_guest_ids,
            emailable: prepared.email_planned,
            bell_count: prepared.bell_planned,
            reviewed: prepared.reviewed,
        })
    }

    /// Commits a reviewed invitation send: recomputes destinations and message
    /// fingerprints under lock, verifies the reviewed binding when supplied,
    /// stores the approved snapshot privately, sends bell notifications, and
    /// queues `{send_id}` for email delivery.
    pub(crate) async fn send_invites(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        input: &SendInvitesInput,
    ) -> WriteResult<Invites> {
        let activity = store::editable_now(tx.sql(), scope, id, true).await?;
        // Lock all guests on this activity in stable ID order before evaluating
        // so concurrent guest edits wait for this decision.
        tx.sql()
            .query(
                "SELECT id FROM core_activity_guests WHERE tenant_id=$1 AND activity_id=$2 ORDER BY id FOR UPDATE",
                &[&scope.tenant(), &activity.id],
            )
            .await
            .map_err(Error::from)?;

        let prepared = self
            .evaluate_invites(tx.sql(), scope, activity, input.guest_ids.as_deref())
            .await?;

        if let Some(expected) = &input.reviewed {
            let expected_map: BTreeMap<i64, &str> = expected
                .iter()
                .map(|item| (item.guest_id, item.fingerprint.as_str()))
                .collect();
            let actual_map: BTreeMap<i64, &str> = prepared
                .reviewed
                .iter()
                .map(|item| (item.guest_id, item.fingerprint.as_str()))
                .collect();
            if expected_map != actual_map {
                return Err(WriteError::Stale);
            }
        }

        let selected: Vec<&PreparedGuest> = prepared
            .guests
            .iter()
            .filter(|g| g.default_selected)
            .collect();

        if selected.is_empty() {
            return Ok(Invites {
                send_id: None,
                activity: prepared.activity,
                message: prepared.message,
                guests: Vec::new(),
                attempts: Vec::new(),
                skipped: prepared.skipped_guest_ids,
                emailable: 0,
                bell_count: 0,
                reviewed: prepared.reviewed,
            });
        }

        let selected_ids: Vec<i64> = selected.iter().map(|g| g.guest.id).collect();
        let tenant = scope.tenant();
        let sender = scope.user();
        let activity_id = prepared.activity.id;
        let msg = prepared.message.clone();

        struct PlannedAttempt {
            guest_id: i64,
            channel: InviteChannel,
            user_id: Option<i64>,
            person_id: Option<i64>,
            email: Option<String>,
            fingerprint: String,
            message_id: Option<String>,
        }
        let planned_attempts: Vec<PlannedAttempt> = selected
            .iter()
            .map(|item| {
                let message_id = (item.channel == InviteChannel::Email).then(|| {
                    format!(
                        "<inv-{}-{}-{}@bilibi.invalid>",
                        activity_id,
                        item.guest.id,
                        Uuid::new_v4().simple()
                    )
                });
                PlannedAttempt {
                    guest_id: item.guest.id,
                    channel: item.channel,
                    user_id: item.guest.user_id,
                    person_id: item.guest.person.map(|p| p.get()),
                    email: item.email.clone(),
                    fingerprint: item.fingerprint.clone().unwrap_or_default(),
                    message_id,
                }
            })
            .collect();

        let (send_id, invited_at, invited_guests, attempts) = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let rows = sql
                        .query(
                            &format!(
                                "WITH targets AS MATERIALIZED (
                                     SELECT id, invited_at, invite_sent_at, invite_sent_for_at FROM core_activity_guests
                                     WHERE tenant_id=$1 AND activity_id=$2 AND id=ANY($3)
                                     ORDER BY id FOR UPDATE
                                 ), request AS (
                                     SELECT greatest(clock_timestamp(),
                                         max(greatest(invited_at, invite_sent_at, invite_sent_for_at)) + interval '1 microsecond') AS at
                                     FROM targets
                                 )
                                 UPDATE core_activity_guests SET invited_at=request.at FROM request
                                 WHERE tenant_id=$1 AND activity_id=$2 AND id IN (SELECT id FROM targets)
                                 RETURNING {GUEST_COLUMNS}"
                            ),
                            &[&tenant, &activity_id, &selected_ids],
                        )
                        .await?;
                    let invited = rows.iter().map(guest_row).collect::<Result<Vec<_>>>()?;
                    let at = invited
                        .iter()
                        .find_map(|g| g.invited_at)
                        .ok_or(Error::Internal)?;

                    let send_row = sql
                        .query_one(
                            "INSERT INTO core_activity_invitation_sends
                                (tenant_id, activity_id, sender_user_id, requested_at, subject, body, reply_to_name, reply_to_email, join_url, when_text, fingerprint)
                             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)
                             RETURNING id",
                            &[
                                &tenant,
                                &activity_id,
                                &sender,
                                &system(Some(at)),
                                &msg.subject,
                                &msg.body,
                                &msg.reply_to_name,
                                &msg.reply_to_email,
                                &msg.join_url,
                                &msg.when_text,
                                &msg.fingerprint,
                            ],
                        )
                        .await?;
                    let send_id: i64 = send_row.get(0);

                    let mut attempts = Vec::with_capacity(planned_attempts.len());
                    for item in planned_attempts {
                        let (status, attempted, settled) = match item.channel {
                            InviteChannel::Bell => ("sent", Some(at), Some(at)),
                            InviteChannel::Email => ("queued", None, None),
                        };
                        let row = sql
                            .query_one(
                                &format!(
                                    "INSERT INTO core_activity_invitation_attempts
                                        (tenant_id, send_id, activity_id, guest_id, channel, target_user_id, target_person_id, target_email, fingerprint, status, message_id, attempted_at, settled_at)
                                     VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
                                     RETURNING {ATTEMPT_COLUMNS}"
                                ),
                                &[
                                    &tenant,
                                    &send_id,
                                    &activity_id,
                                    &item.guest_id,
                                    &item.channel.code(),
                                    &item.user_id,
                                    &item.person_id,
                                    &item.email,
                                    &item.fingerprint,
                                    &status,
                                    &item.message_id,
                                    &system(attempted),
                                    &system(settled),
                                ],
                            )
                            .await?;
                        attempts.push(attempt_from_row(&row)?);
                    }

                    let changes = invited
                        .iter()
                        .map(|g| Change {
                            kind: GUEST_RECORD.into(),
                            id: g.id,
                            old: json!({"activity_id": activity_id}),
                            new: json!({"activity_id": activity_id, "send_id": send_id, "invited_at": at.to_string()}),
                        })
                        .collect();
                    Ok(((send_id, at, invited, attempts), changes))
                })
            })
            .await?;

        let _ = invited_at;
        let accounts: Vec<i64> = invited_guests.iter().filter_map(|g| g.user_id).collect();
        if !accounts.is_empty() {
            let kind = prepared.activity.shape().label().to_lowercase();
            let title: String = prepared.activity.title.chars().take(140).collect();
            let notice = bilibi_notifications::Notice::new(format!("Invitation: {title}"))
                .kind("core.activity.invitation")
                .body(format!(
                    "You are invited to this {kind}. Open it for the time and the details, and to answer."
                ))
                .url(format!("/activities/{activity_id}"))
                .icon("calendar");
            self.notifications
                .notify(tx, scope, &accounts, &notice)
                .await?;
        }
        if attempts
            .iter()
            .any(|attempt| attempt.channel == InviteChannel::Email)
        {
            self.queue
                .enqueue_for(tx, scope, WORKER, json!({"send_id": send_id}))
                .await?;
        }

        let emailable = attempts
            .iter()
            .filter(|a| a.channel == InviteChannel::Email)
            .count();
        let bell_count = attempts
            .iter()
            .filter(|a| a.channel == InviteChannel::Bell)
            .count();
        Ok(Invites {
            send_id: Some(send_id),
            activity: prepared.activity,
            message: prepared.message,
            guests: invited_guests,
            attempts,
            skipped: prepared.skipped_guest_ids,
            emailable,
            bell_count,
            reviewed: prepared.reviewed,
        })
    }
}
