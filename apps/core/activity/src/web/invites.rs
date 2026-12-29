//! Selective invitation review dialog and per-guest delivery status on
//! `/activities/{id}`.
//!
//! Bell-only notifications to colleagues run immediately with no modal;
//! emailing guests outside Bilibi opens one review dialog showing who will be
//! reached, their exact email address, and the exact message that will go out.
use super::{refusal, render, sentences, Clock, Pages, Refusal, STALE};
use crate::{AttemptStatus, GuestRow, InviteAttempt, InviteChannel, PreparedInvites, Reference};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    forbidden, params, Alert, Badge, BadgeKind, Button, ButtonVariant, Card, Fact, Facts, Field,
    Form, Html, InputKind, Modal, ModalWidth, SectionHeading, StatusKind,
};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};

const FORBIDDEN: &str = "send these invitations";
const FAILED: &str = "Invitations were not sent. Try again.";

pub(super) struct InviteModal {
    prepared: PreparedInvites,
    selected: BTreeSet<i64>,
    error: Option<String>,
}

pub(super) enum InviteOutcome {
    Closed(Option<(StatusKind, String)>),
    Open,
}

impl InviteModal {
    /// Starts an invitation flow from the header button: runs immediately when
    /// only internal bell notifications are eligible, or opens the review dialog.
    pub(super) async fn start(
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        credential: &str,
        activity_id: i64,
    ) -> Result<(Option<Self>, Option<(StatusKind, String)>)> {
        let prepared = match pages
            .activities
            .prepare_invites(db, scope, activity_id, None)
            .await
        {
            Ok(prepared) => prepared,
            Err(error) => {
                let message = prepare_error_message(error)?;
                return Ok((None, Some((StatusKind::Error, message))));
            }
        };

        let any_eligible_email = prepared
            .guests
            .iter()
            .any(|g| g.eligible && g.channel == InviteChannel::Email);
        if !any_eligible_email && prepared.bell_planned > 0 {
            let guest_ids: Vec<i64> = prepared
                .guests
                .iter()
                .filter(|g| g.default_selected)
                .map(|g| g.guest.id)
                .collect();
            let reviewed: Vec<Value> = prepared
                .reviewed
                .iter()
                .map(|r| json!({"guest_id": r.guest_id, "fingerprint": r.fingerprint}))
                .collect();
            let flash = submit_invites(
                db,
                pages,
                scope,
                credential,
                "request_send_invites",
                activity_id,
                &guest_ids,
                &reviewed,
            )
            .await?;
            return Ok((None, Some(flash)));
        }

        let selected: BTreeSet<i64> = prepared
            .guests
            .iter()
            .filter(|g| g.default_selected)
            .map(|g| g.guest.id)
            .collect();
        Ok((
            Some(Self {
                prepared,
                selected,
                error: None,
            }),
            None,
        ))
    }

    /// Opens the review dialog pre-selecting one specific guest (for Retry /
    /// Resend / Review & send on a guest row).
    pub(super) async fn for_guest(
        db: &Db,
        pages: &Pages,
        scope: &Scope,
        activity_id: i64,
        guest_id: i64,
    ) -> Result<(Option<Self>, Option<(StatusKind, String)>)> {
        let prepared = match pages
            .activities
            .prepare_invites(db, scope, activity_id, None)
            .await
        {
            Ok(prepared) => prepared,
            Err(error) => {
                let message = prepare_error_message(error)?;
                return Ok((None, Some((StatusKind::Error, message))));
            }
        };
        let mut selected = BTreeSet::new();
        if prepared
            .guests
            .iter()
            .any(|g| g.guest.id == guest_id && g.eligible)
        {
            selected.insert(guest_id);
        }
        Ok((
            Some(Self {
                prepared,
                selected,
                error: None,
            }),
            None,
        ))
    }

    pub(super) fn read_form(&mut self, value: &Value) -> Result<()> {
        let form = params::form_values_checked(value, "invites", params::FIELD_LIMIT)
            .map_err(Error::refused)?;
        if form.is_empty() {
            return Ok(());
        }
        let mut next = BTreeSet::new();
        for guest in &self.prepared.guests {
            if !guest.eligible {
                continue;
            }
            let key = format!("g_{}", guest.guest.id);
            if form
                .get(&key)
                .is_some_and(|v| v == "true" || v == "on" || v == "1")
            {
                next.insert(guest.guest.id);
            }
        }
        self.selected = next;
        self.error = None;
        Ok(())
    }

    pub(super) async fn submit(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        credential: &str,
        activity_id: i64,
        value: &Value,
    ) -> Result<InviteOutcome> {
        self.read_form(value)?;
        if self.selected.is_empty() {
            self.error = Some("Choose at least one guest.".into());
            return Ok(InviteOutcome::Open);
        }
        let mut guest_ids = Vec::new();
        let mut reviewed = Vec::new();
        for guest in &self.prepared.guests {
            if guest.eligible && self.selected.contains(&guest.guest.id) {
                guest_ids.push(guest.guest.id);
                if let Some(fp) = &guest.fingerprint {
                    reviewed.push(json!({"guest_id": guest.guest.id, "fingerprint": fp}));
                }
            }
        }
        let call = pages.call(
            scope,
            credential,
            "send_invites",
            "core.activity.send_invites",
        );
        match pages
            .contracts
            .submit(
                db,
                &call,
                json!({
                    "id": activity_id,
                    "guest_ids": guest_ids,
                    "reviewed": reviewed,
                }),
            )
            .await
        {
            Ok(result) => Ok(InviteOutcome::Closed(Some(format_send_result(&result)?))),
            Err(error) => match refusal(error, FORBIDDEN, FAILED)? {
                Refusal::Message(message) if message == STALE => {
                    if let Ok(fresh) = pages
                        .activities
                        .prepare_invites(db, scope, activity_id, None)
                        .await
                    {
                        let still_eligible: BTreeSet<i64> = fresh
                            .guests
                            .iter()
                            .filter(|g| g.eligible && self.selected.contains(&g.guest.id))
                            .map(|g| g.guest.id)
                            .collect();
                        self.prepared = fresh;
                        self.selected = still_eligible;
                    }
                    self.error = Some(
                        "Details or a guest email changed. Review the updated preview and send again."
                            .into(),
                    );
                    Ok(InviteOutcome::Open)
                }
                Refusal::Message(message) => {
                    self.error = Some(message);
                    Ok(InviteOutcome::Open)
                }
                Refusal::Fields(fields) => {
                    self.error = Some(sentences(&fields));
                    Ok(InviteOutcome::Open)
                }
            },
        }
    }

    pub(super) async fn render(&self, db: &mut Db, pages: &Pages, scope: &Scope) -> Result<Html> {
        let user_ids: Vec<i64> = self
            .prepared
            .guests
            .iter()
            .filter_map(|g| g.guest.user_id)
            .collect();
        let user_names = pages.names(db, scope, &user_ids).await?;
        let people_refs: Vec<Reference> = self
            .prepared
            .guests
            .iter()
            .filter_map(|g| {
                g.guest
                    .person
                    .map(|p| Reference::new("person", p.get().to_string()))
            })
            .collect();
        let resolved_people = pages.records.resolve(db, scope, &people_refs).await?;
        let person_names: HashMap<i64, String> = resolved_people
            .into_iter()
            .filter_map(|r| Some((r.id.parse::<i64>().ok()?, r.label?)))
            .collect();

        let mut body = Html::EMPTY;
        if let Some(error) = &self.error {
            body.push(&render(Alert {
                kind: StatusKind::Error,
                id: "activity-invites-error",
                class: "mb-2",
                body: Html::text(error),
            })?);
        }

        // Hidden marker ensures form_values_checked is non-empty even when all
        // checkboxes are unticked.
        body.push(&render(
            Field::in_form("invites", "present")
                .id("activity-invites-present")
                .kind(InputKind::Hidden)
                .value("1"),
        )?);

        body.push(&render(SectionHeading {
            id: "activity-invites-recipients-heading",
            title: "Recipients",
            ..SectionHeading::default()
        })?);

        let mut eligible_count = 0usize;
        let mut selected_email = 0usize;
        let mut selected_bell = 0usize;
        let mut excluded: Vec<(String, &'static str)> = Vec::new();

        for item in &self.prepared.guests {
            let who = match (item.guest.user_id, item.guest.person, &item.guest.email) {
                (Some(uid), _, _) => user_names
                    .get(&uid)
                    .cloned()
                    .unwrap_or_else(|| format!("User #{uid}")),
                (_, Some(pid), _) => person_names
                    .get(&pid.get())
                    .cloned()
                    .unwrap_or_else(|| format!("Person #{}", pid.get())),
                (_, _, Some(email)) => email.clone(),
                _ => "Guest".to_owned(),
            };

            if !item.eligible {
                excluded.push((who, skip_label(item.skip_reason)));
                continue;
            }
            eligible_count += 1;
            let checked = self.selected.contains(&item.guest.id);
            if checked {
                match item.channel {
                    InviteChannel::Email => selected_email += 1,
                    InviteChannel::Bell => selected_bell += 1,
                }
            }

            let destination = match item.channel {
                InviteChannel::Bell => format!("{who} — Bell"),
                InviteChannel::Email => match &item.email {
                    Some(email) if email.eq_ignore_ascii_case(&who) => email.clone(),
                    Some(email) => format!("{who} — {email}"),
                    None => who,
                },
            };
            let label = if item.skip_reason == Some("already_sent") {
                format!("{destination} (already sent)")
            } else {
                destination
            };
            let key = format!("g_{}", item.guest.id);
            body.push(&render(
                Field::in_form("invites", &key)
                    .id(format!("activity-invite-guest-{}", item.guest.id))
                    .label(label)
                    .kind(InputKind::Checkbox)
                    .checked(checked),
            )?);
        }

        if eligible_count == 0 {
            body.push(&render(Alert {
                kind: StatusKind::Warning,
                id: "activity-invites-none-eligible",
                class: "ui-before",
                body: Html::text(
                    "No eligible guests to invite. Add an active account or a guest with a usable email address.",
                ),
            })?);
        }

        if !excluded.is_empty() {
            let mut ex_items = Vec::with_capacity(excluded.len());
            let ids: Vec<String> = (0..excluded.len())
                .map(|i| format!("activity-invite-excluded-{i}"))
                .collect();
            for ((who, reason), id) in excluded.iter().zip(&ids) {
                ex_items.push(Fact {
                    title: who,
                    id,
                    value: render(Badge::status(BadgeKind::Neutral, reason))?,
                });
            }
            body.push(&render(SectionHeading {
                id: "activity-invites-excluded-heading",
                title: "Not invited",
                ..SectionHeading::default()
            })?);
            body.push(&render(Facts {
                id: "activity-invites-excluded",
                items: ex_items,
            })?);
        }

        if selected_email > 0 {
            body.push(&render_email_preview(&self.prepared.message)?);
        }

        let mut actions = render(Button {
            id: "activity-invites-cancel",
            button_type: "button",
            event: "close_invites",
            body: Html::text(if eligible_count == 0 {
                "Close"
            } else {
                "Cancel"
            }),
            ..Button::default()
        })?;
        if eligible_count > 0 {
            let submit_label = match (selected_email, selected_bell) {
                (0, 0) => "Send invitations".to_owned(),
                (1, 0) => "Send 1 email".to_owned(),
                (n, 0) => format!("Send {n} emails"),
                (0, 1) => "Notify 1 colleague".to_owned(),
                (0, m) => format!("Notify {m} colleagues"),
                (1, 1) => "Send 1 email & notify 1".to_owned(),
                (n, m) => format!("Send {n} emails & notify {m}"),
            };
            actions.push(&render(Button {
                id: "activity-invites-submit",
                button_type: "submit",
                variant: ButtonVariant::Primary,
                working: "Sending…",
                body: Html::text(&submit_label),
                ..Button::default()
            })?);
        }

        let form = Form {
            id: "activity-invites-form",
            event: "invites_change",
            change: true,
            body,
            actions,
            ..Form::default()
        }
        .submit_event("send_invites")
        .map_err(|_| Error::Internal)?;

        render(Modal {
            id: "activity-invites-modal",
            title: "Send invitations",
            cancel_event: "close_invites",
            close_icon: true,
            width: ModalWidth::Wide,
            body: form,
            ..Modal::default()
        })
    }
}

fn render_email_preview(msg: &crate::InviteMessage) -> Result<Html> {
    let mut rows: Vec<(&str, &str, Html)> = Vec::new();
    rows.push((
        "Subject",
        "activity-invite-preview-subject",
        Html::text(&msg.subject),
    ));
    if let Some(email) = &msg.reply_to_email {
        let reply = match &msg.reply_to_name {
            Some(name) if !name.is_empty() => format!("{name} <{email}>"),
            _ => email.clone(),
        };
        rows.push((
            "Reply-To",
            "activity-invite-preview-reply",
            Html::text(&reply),
        ));
    }
    if !msg.when_text.is_empty() {
        rows.push((
            "When",
            "activity-invite-preview-when",
            Html::text(&msg.when_text),
        ));
    }
    if let Some(loc) = &msg.location {
        if !loc.trim().is_empty() {
            rows.push(("Where", "activity-invite-preview-where", Html::text(loc)));
        }
    }
    if let Some(join) = &msg.join_url {
        if !join.trim().is_empty() {
            rows.push((
                "Join link",
                "activity-invite-preview-join",
                Html::text(join),
            ));
        }
    }
    if let Some(desc) = &msg.description {
        if !desc.trim().is_empty() {
            rows.push((
                "Description",
                "activity-invite-preview-description",
                Html::text(desc),
            ));
        }
    }
    let facts: Vec<Fact> = rows
        .into_iter()
        .map(|(title, id, value)| Fact { title, id, value })
        .collect();
    let mut card_body = render(SectionHeading {
        id: "activity-invite-preview-heading",
        title: "Email preview",
        ..SectionHeading::default()
    })?;
    card_body.push(&render(Facts {
        id: "activity-invite-preview-facts",
        items: facts,
    })?);
    render(Card {
        id: "activity-invite-preview-card",
        class: "ui-before",
        role: "region",
        labelledby: "activity-invite-preview-heading",
        body: card_body,
        ..Card::default()
    })
}

async fn submit_invites(
    db: &mut Db,
    pages: &Pages,
    scope: &Scope,
    credential: &str,
    event: &str,
    activity_id: i64,
    guest_ids: &[i64],
    reviewed: &[Value],
) -> Result<(StatusKind, String)> {
    let call = pages.call(scope, credential, event, "core.activity.send_invites");
    match pages
        .contracts
        .submit(
            db,
            &call,
            json!({
                "id": activity_id,
                "guest_ids": guest_ids,
                "reviewed": reviewed,
            }),
        )
        .await
    {
        Ok(result) => format_send_result(&result),
        Err(error) => Ok((
            StatusKind::Error,
            match refusal(error, FORBIDDEN, FAILED)? {
                Refusal::Message(msg) => msg,
                Refusal::Fields(fields) => sentences(&fields),
            },
        )),
    }
}

fn format_send_result(result: &Value) -> Result<(StatusKind, String)> {
    let result = &result["result"];
    let queued = result["email_queued"].as_u64().ok_or(Error::Internal)?;
    let told = result["notified_in_bell"].as_u64().ok_or(Error::Internal)?;
    let skipped = result["skipped_guest_ids"]
        .as_array()
        .ok_or(Error::Internal)?
        .len();
    let mut parts = Vec::new();
    if queued == 1 {
        parts.push("1 email queued".to_owned());
    } else if queued > 1 {
        parts.push(format!("{queued} emails queued"));
    }
    if told == 1 {
        parts.push("1 colleague notified in the bell".to_owned());
    } else if told > 1 {
        parts.push(format!("{told} colleagues notified in the bell"));
    }
    if skipped > 0 {
        parts.push(format!("{skipped} skipped"));
    }
    Ok(if queued + told == 0 {
        (
            StatusKind::Error,
            "Add a guest with an active account or usable email address.".into(),
        )
    } else {
        (StatusKind::Success, format!("{}.", parts.join(", ")))
    })
}

fn prepare_error_message(error: crate::WriteError) -> Result<String> {
    Ok(match error {
        crate::WriteError::Access(e @ (Error::Unauthorized | Error::StepUpRequired { .. })) => {
            return Err(e);
        }
        crate::WriteError::Forbidden | crate::WriteError::Access(Error::Forbidden) => {
            forbidden(FORBIDDEN)
        }
        crate::WriteError::NotFound => "The activity could not be found.".into(),
        crate::WriteError::AlreadyClosed => "This activity is already done.".into(),
        crate::WriteError::Stale => STALE.into(),
        crate::WriteError::Invalid(errors) => errors
            .into_iter()
            .map(|e| bilibi_ui::error_sentence(super::label(e.field), &e.message))
            .collect::<Vec<_>>()
            .join(" "),
        _ => FAILED.into(),
    })
}

fn skip_label(reason: Option<&str>) -> &'static str {
    match reason {
        Some("declined") => "Declined",
        Some("no_email") => "No usable email address",
        Some("ineligible_account") => "Account cannot receive notifications",
        Some("already_sent") => "Already sent",
        Some("details_changed") => "Details changed",
        Some("address_changed") => "Email address changed",
        Some("contact_blocked") => "Contact opted out",
        Some("activity_closed") => "Activity closed",
        Some("activity_past") => "Time passed",
        Some("sender_forbidden") => "Permission changed",
        Some("guest_removed") => "Guest removed",
        _ => "Not eligible",
    }
}

fn fail_label(reason: Option<&str>) -> &'static str {
    match reason {
        Some("job_cancelled") => "Send cancelled",
        Some("mail_not_configured") => "Mail not configured",
        Some("delivery_refused") => "Delivery refused",
        Some("retries_exhausted") => "Could not deliver",
        _ => "Email failed",
    }
}

/// Renders one guest's invitation status and recovery action beside their row
/// on `/activities/{id}`.
pub(super) fn guest_status(
    guest: &GuestRow,
    latest: Option<&InviteAttempt>,
    has_usable_email: bool,
    timed: bool,
    can_retry: bool,
    clock: &Clock,
) -> Result<Html> {
    let mut out = Html::EMPTY;
    if timed && guest.user_id.is_none() && !has_usable_email {
        out.push(&Html::text(" "));
        out.push(&render(Badge::status(
            BadgeKind::Warning,
            "No usable email address",
        ))?);
    }

    let Some(attempt) = latest else {
        // Fallback for pre-017 rows with no attempt record.
        if guest.user_id.is_some() {
            if let Some(time) = guest.invited_at {
                out.push(&Html::text(" · Notified in bell "));
                out.push(&clock.time(&format!("activity-guest-{}-invited", guest.id), time)?);
            }
        } else {
            if let Some(sent) = guest.invite_sent_at {
                out.push(&Html::text(" · Invitation email sent "));
                out.push(&clock.time(&format!("activity-guest-{}-sent", guest.id), sent)?);
            }
            let handled_at = guest.invite_sent_for_at.or(guest.invite_sent_at);
            if let Some(pending) = guest
                .invited_at
                .filter(|at| handled_at.is_none_or(|handled| handled < *at))
            {
                out.push(&Html::text(" · Send unconfirmed "));
                out.push(&clock.time(&format!("activity-guest-{}-invited", guest.id), pending)?);
            }
        }
        return Ok(out);
    };

    match attempt.channel {
        InviteChannel::Bell => {
            let at = attempt.settled_at.unwrap_or(attempt.created_at);
            out.push(&Html::text(" · Notified in bell "));
            out.push(&clock.time(&format!("activity-guest-{}-bell", guest.id), at)?);
        }
        InviteChannel::Email => {
            // Keep earlier confirmed acceptance visible when a later resend is
            // queued, unconfirmed, skipped or failed.
            if attempt.status != AttemptStatus::Sent && attempt.status != AttemptStatus::Bounced {
                if let Some(sent) = guest.invite_sent_at {
                    out.push(&Html::text(" · Invitation email sent "));
                    out.push(&clock.time(&format!("activity-guest-{}-sent", guest.id), sent)?);
                }
            }
            match attempt.status {
                AttemptStatus::Sent => {
                    let at = attempt
                        .settled_at
                        .or(guest.invite_sent_at)
                        .unwrap_or(attempt.created_at);
                    out.push(&Html::text(" · Invitation email sent "));
                    out.push(&clock.time(&format!("activity-guest-{}-sent", guest.id), at)?);
                }
                AttemptStatus::Queued => {
                    out.push(&Html::text(" · "));
                    out.push(&render(Badge::status(BadgeKind::Neutral, "Email queued"))?);
                }
                AttemptStatus::Unconfirmed => {
                    out.push(&Html::text(" · "));
                    out.push(&render(Badge::status(
                        BadgeKind::Warning,
                        "Send unconfirmed",
                    ))?);
                    if can_retry && has_usable_email {
                        out.push(&retry_button(guest.id, "Resend")?);
                    }
                }
                AttemptStatus::Bounced => {
                    out.push(&Html::text(" · "));
                    out.push(&render(Badge::status(BadgeKind::Danger, "Email bounced"))?);
                    if can_retry && has_usable_email {
                        out.push(&retry_button(guest.id, "Resend")?);
                    }
                }
                AttemptStatus::Failed => {
                    let label = fail_label(attempt.reason.as_deref());
                    let kind = if attempt.reason.as_deref() == Some("job_cancelled") {
                        BadgeKind::Neutral
                    } else {
                        BadgeKind::Danger
                    };
                    out.push(&Html::text(" · "));
                    out.push(&render(Badge::status(kind, label))?);
                    if can_retry && has_usable_email {
                        out.push(&retry_button(guest.id, "Retry")?);
                    }
                }
                AttemptStatus::Skipped => {
                    let reason = skip_label(attempt.reason.as_deref());
                    out.push(&Html::text(" · "));
                    out.push(&render(Badge::status(
                        BadgeKind::Warning,
                        &format!("Skipped · {reason}"),
                    ))?);
                    if can_retry && has_usable_email {
                        out.push(&retry_button(guest.id, "Review & send")?);
                    }
                }
            }
        }
    }
    Ok(out)
}

fn retry_button(guest_id: i64, label: &str) -> Result<Html> {
    let mut out = Html::text(" ");
    let id_val = guest_id.to_string();
    out.push(&render(Button {
        id: &format!("activity-guest-{guest_id}-retry-invite"),
        button_type: "button",
        event: "retry_invite",
        name: "guest",
        value: &id_val,
        body: Html::text(label),
        ..Button::default()
    })?);
    Ok(out)
}
