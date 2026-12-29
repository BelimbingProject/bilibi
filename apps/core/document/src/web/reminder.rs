//! Renewal reminder presentation and the Assign cover modal on `/documents/{id}`,
//! plus the Reminder cell on `/documents`.
use super::{render, Clock, Pages, Refusal};
use crate::{
    ExpiryReminder, ReminderStatus, REASON_ACCESS_ENDED, REASON_ASSIGNEE_INELIGIBLE,
    REASON_NO_ACTIVITY_ACCESS, REASON_SYSTEM_FILER, REASON_TASK_MISSING, REASON_TASK_UNLINKED,
    VIEW,
};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    error_sentence, params, ActionLink, Attrs, Badge, BadgeKind, Button, ButtonVariant, Choice,
    Combobox, Form, Html, Modal, StatusKind,
};
use jiff::Timestamp;
use serde_json::{json, Value};

#[derive(Default)]
pub(super) struct CoverState {
    modal: Option<CoverDraft>,
}

struct CoverDraft {
    assignee: String,
    options: Vec<Choice>,
    can_share: bool,
    errors: Vec<String>,
}

pub(super) enum Outcome {
    NotMine,
    Handled(Option<(StatusKind, String)>),
    OpenShare,
}

impl CoverState {
    pub(super) async fn handle(
        &mut self,
        db: &mut Db,
        pages: &Pages,
        scope: &Scope,
        credential: &str,
        document: i64,
        name: &str,
        value: &Value,
    ) -> Result<Outcome> {
        match name {
            "set_reminder" => {
                let current = pages.documents.get(db, scope, document).await?;
                match pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "set_reminder",
                        "core.document.reminder.set",
                        json!({"id": document, "version": current.version}),
                        "The reminder was not set. Try again.",
                    )
                    .await?
                {
                    Ok(_) => Ok(Outcome::Handled(Some((
                        StatusKind::Success,
                        "Renewal reminder set.".into(),
                    )))),
                    Err(refusal) => Ok(Outcome::Handled(Some((StatusKind::Error, refusal.text())))),
                }
            }
            "open_cover" => {
                let (options, can_share) = load_choices(db, pages, scope, document).await?;
                let default_value = options
                    .first()
                    .map(|choice| choice.value.clone())
                    .unwrap_or_default();
                self.modal = Some(CoverDraft {
                    assignee: default_value,
                    options,
                    can_share,
                    errors: Vec::new(),
                });
                Ok(Outcome::Handled(None))
            }
            "close_cover" => {
                self.modal = None;
                Ok(Outcome::Handled(None))
            }
            "open_share_from_cover" => {
                self.modal = None;
                Ok(Outcome::OpenShare)
            }
            "cover_change" => {
                if let Some(draft) = &mut self.modal {
                    let form = params::form_values_checked(value, "cover", params::FIELD_LIMIT)
                        .map_err(Error::refused)?;
                    if let Some(assignee) = form.get("assignee_user_id") {
                        draft.assignee = assignee.trim().to_owned();
                        draft.errors.clear();
                    }
                }
                Ok(Outcome::Handled(None))
            }
            "assign_cover" => {
                let Some(draft) = &mut self.modal else {
                    return Ok(Outcome::Handled(None));
                };
                let form = params::form_values_checked(value, "cover", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                if let Some(assignee) = form.get("assignee_user_id") {
                    draft.assignee = assignee.trim().to_owned();
                }
                let Ok(assignee_id) = draft.assignee.parse::<i64>() else {
                    draft.errors = vec!["Choose a person.".into()];
                    return Ok(Outcome::Handled(None));
                };
                let current = pages.documents.get(db, scope, document).await?;
                match pages
                    .submit(
                        db,
                        scope,
                        credential,
                        "assign_cover",
                        "core.document.reminder.set",
                        json!({
                            "id": document,
                            "version": current.version,
                            "assignee_user_id": assignee_id,
                        }),
                        "The reminder was not assigned. Try again.",
                    )
                    .await?
                {
                    Ok(_) => {
                        self.modal = None;
                        let message = if assignee_id == scope.user() {
                            "Renewal reminder set."
                        } else {
                            "Renewal cover assigned."
                        };
                        Ok(Outcome::Handled(Some((
                            StatusKind::Success,
                            message.into(),
                        ))))
                    }
                    Err(Refusal::Fields(fields)) => {
                        draft.errors = fields
                            .values()
                            .flatten()
                            .map(|msg| error_sentence("Assigned to", msg))
                            .collect();
                        if draft.errors.is_empty() {
                            draft.errors.push("The reminder was not assigned.".into());
                        }
                        Ok(Outcome::Handled(None))
                    }
                    Err(Refusal::Message(message)) => {
                        draft.errors = vec![message];
                        Ok(Outcome::Handled(None))
                    }
                }
            }
            _ => Ok(Outcome::NotMine),
        }
    }

    pub(super) fn render_modal(&self) -> Result<Html> {
        let Some(draft) = &self.modal else {
            return Ok(Html::EMPTY);
        };
        let mut required = Attrs::default();
        required.required = true;
        let fields = render(
            Combobox::new("document-cover-assignee", "cover[assignee_user_id]")
                .label("Assigned to")
                .attrs(required)
                .value(draft.assignee.clone())
                .options(draft.options.clone())
                .errors(draft.errors.clone()),
        )?;
        let mut actions = Html::EMPTY;
        if draft.can_share {
            actions.push(&render(Button {
                id: "document-cover-share",
                button_type: "button",
                event: "open_share_from_cover",
                body: Html::text("Share document"),
                ..Button::default()
            })?);
        }
        actions.push(&render(Button {
            id: "document-cover-cancel",
            button_type: "button",
            event: "close_cover",
            body: Html::text("Cancel"),
            ..Button::default()
        })?);
        actions.push(&render(Button {
            id: "document-cover-save",
            button_type: "submit",
            variant: ButtonVariant::Primary,
            working: "Saving…",
            body: Html::text("Assign cover"),
            ..Button::default()
        })?);
        let body = Form {
            id: "document-cover-form",
            event: "cover_change",
            change: true,
            body: fields,
            actions,
            ..Form::default()
        }
        .submit_event("assign_cover")
        .map_err(|_| Error::Internal)?;
        render(Modal {
            id: "document-cover-modal",
            title: "Assign renewal cover",
            cancel_event: "close_cover",
            close_icon: true,
            body,
            ..Modal::default()
        })
    }
}

async fn load_choices(
    db: &Db,
    pages: &Pages,
    scope: &Scope,
    document: i64,
) -> Result<(Vec<Choice>, bool)> {
    let now = Timestamp::now();
    match pages.documents.access(db, scope, document).await {
        Ok(grants) => {
            let active_ids: Vec<i64> = grants
                .into_iter()
                .filter(|g| g.can_view && g.expires_at.is_none_or(|at| at > now))
                .map(|g| g.user_id)
                .collect();
            let names = pages.names(db, scope, &active_ids).await?;
            let mut choices: Vec<Choice> = active_ids
                .into_iter()
                .map(|uid| {
                    let label = names
                        .get(&uid)
                        .cloned()
                        .unwrap_or_else(|| format!("Account #{uid}"));
                    Choice::new(label, uid.to_string())
                })
                .collect();
            choices.sort_by(|a, b| a.label.to_lowercase().cmp(&b.label.to_lowercase()));
            Ok((choices, true))
        }
        Err(crate::WriteError::Forbidden) => {
            let hits = match pages.users.search_staff(db, scope, VIEW, "").await {
                Ok(hits) => hits,
                Err(Error::Forbidden) => Vec::new(),
                Err(error) => return Err(error),
            };
            let choices = hits
                .into_iter()
                .map(|hit| {
                    let label = if hit.name.trim().is_empty() {
                        format!("Account #{}", hit.id)
                    } else {
                        hit.name
                    };
                    Choice::new(label, hit.id.to_string())
                })
                .collect();
            Ok((choices, false))
        }
        Err(crate::WriteError::Access(error)) => Err(error),
        Err(_) => Ok((Vec::new(), false)),
    }
}

fn reason_label(reason: Option<&str>) -> Option<&'static str> {
    match reason {
        Some(REASON_NO_ACTIVITY_ACCESS) => Some("Needs Activities access"),
        Some(REASON_SYSTEM_FILER) => Some("Filed automatically"),
        Some(REASON_ASSIGNEE_INELIGIBLE) => Some("Owner cannot take tasks"),
        Some(REASON_ACCESS_ENDED) => Some("Owner lost access"),
        Some(REASON_TASK_MISSING) => Some("Linked task removed"),
        Some(REASON_TASK_UNLINKED) => Some("Linked task moved"),
        _ => None,
    }
}

/// Renders the Document record page's Reminder, Assigned to, and Due facts.
pub(super) fn record_facts(
    clock: &Clock,
    reminder: &ExpiryReminder,
    assignee_name: Option<&str>,
    can_manage_doc: bool,
    can_manage_activities: bool,
) -> Result<Vec<(&'static str, &'static str, Html)>> {
    if reminder.status == ReminderStatus::None {
        return Ok(Vec::new());
    }
    let mut status_html = match reminder.status {
        ReminderStatus::None => Html::EMPTY,
        ReminderStatus::Active if reminder.alerts_can_run => {
            render(Badge::status(BadgeKind::Success, "Active"))?
        }
        ReminderStatus::Active => {
            let mut html = render(Badge::status(BadgeKind::Warning, "Alerts off"))?;
            if reminder.site_reminders_off {
                html.push(&Html::text(" · Site reminders off"));
            }
            html
        }
        ReminderStatus::Completed => render(Badge::status(BadgeKind::Neutral, "Completed"))?,
        ReminderStatus::Private => render(Badge::status(BadgeKind::Neutral, "Private reminder"))?,
        ReminderStatus::Unavailable => render(Badge::status(BadgeKind::Neutral, "Unavailable"))?,
        ReminderStatus::Missing => {
            let mut html = render(Badge::status(BadgeKind::Warning, "No reminder"))?;
            if let Some(detail) = reason_label(reminder.reason.as_deref()) {
                html.push(&Html::text(&format!(" · {detail}")));
            }
            html
        }
        ReminderStatus::Stale => {
            let mut html = render(Badge::status(BadgeKind::Warning, "Needs a reminder"))?;
            if let Some(detail) = reason_label(reminder.reason.as_deref()) {
                html.push(&Html::text(&format!(" · {detail}")));
            }
            html
        }
    };

    if let Some(activity_id) = reminder.activity_id {
        status_html.push(&Html::text(" "));
        status_html.push(&render(ActionLink {
            id: "document-expiry-reminder-task",
            href: &format!("/activities/{activity_id}"),
            body: Html::text("Open task"),
            ..ActionLink::default()
        })?);
    }

    if can_manage_doc && can_manage_activities {
        if matches!(
            reminder.status,
            ReminderStatus::Missing | ReminderStatus::Stale | ReminderStatus::Completed
        ) {
            status_html.push(&Html::text(" "));
            status_html.push(&render(Button {
                id: "document-set-reminder",
                button_type: "button",
                event: "set_reminder",
                working: "Setting…",
                body: Html::text("Set reminder"),
                ..Button::default()
            })?);
        }
        status_html.push(&Html::text(" "));
        status_html.push(&render(Button {
            id: "document-assign-cover",
            button_type: "button",
            event: "open_cover",
            body: Html::text("Assign cover"),
            ..Button::default()
        })?);
    }

    let mut rows = vec![("Reminder", "expiry-reminder", status_html)];
    if matches!(
        reminder.status,
        ReminderStatus::Active | ReminderStatus::Completed
    ) {
        if let Some(name) = assignee_name {
            rows.push(("Assigned to", "expiry-assignee", Html::text(name)));
        }
        if let Some(due_at) = reminder.due_at {
            rows.push((
                "Due",
                "expiry-due",
                clock.html("document-expiry-due", due_at)?,
            ));
        }
    }
    Ok(rows)
}

/// Renders the Reminder cell on the Documents list.
pub(super) fn list_cell(
    clock: &Clock,
    document_id: i64,
    reminder: Option<&ExpiryReminder>,
    compact: bool,
) -> Result<Html> {
    let Some(reminder) = reminder else {
        return Ok(Html::EMPTY);
    };
    match reminder.status {
        ReminderStatus::None => Ok(Html::EMPTY),
        ReminderStatus::Active if reminder.alerts_can_run => {
            let mut html = render(Badge::status(BadgeKind::Success, "Active"))?;
            if !compact {
                if let Some(due_at) = reminder.due_at {
                    html.push(&Html::text(" · "));
                    html.push(
                        &clock.html(&format!("documents-{document_id}-reminder-due"), due_at)?,
                    );
                }
            }
            Ok(html)
        }
        ReminderStatus::Active => render(Badge::status(BadgeKind::Warning, "Alerts off")),
        ReminderStatus::Completed => render(Badge::status(BadgeKind::Neutral, "Completed")),
        ReminderStatus::Private => render(Badge::status(BadgeKind::Neutral, "Private reminder")),
        ReminderStatus::Unavailable => render(Badge::status(BadgeKind::Neutral, "Unavailable")),
        ReminderStatus::Missing => render(Badge::status(BadgeKind::Warning, "No reminder")),
        ReminderStatus::Stale => render(Badge::status(BadgeKind::Warning, "Needs a reminder")),
    }
}
