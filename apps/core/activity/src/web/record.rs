//! `/activities/{id}`: one activity, read first and edited in place, with
//! its guests (add, remove, answers, Send invites) and a warning when its
//! time overlaps another call or meeting of the same people. Delete and Send
//! invites ask first; Mark done closes immediately; every write calls its
//! contract through `PageContracts`. An occurrence of a repeating series is
//! edited in place on its own (an exception); Change series reaches it and
//! the later ones, or all of them, and Delete asks which.
mod events;
mod facts;
mod guests;
mod series;
use super::{
    availability, company, event, field_of,
    form::Dialog,
    guest_person::{self, PersonDialog},
    icon,
    invites::{self, InviteModal, InviteOutcome},
    label, refusal, related_kinds, reminder_choices, render, reopen_activity, sentences,
    series_delete, status_badge, BrowserZone, Clock, Pages, Refusal, Region, DONE_FAILED,
    DONE_FORBIDDEN, FIELDS, NO_DESK,
};
use crate::{Activity, Direction, GuestRow, InviteAttempt, Priority, Reference, Response, Shape};
use askama::Template;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_records::{Hit, Resolved};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    choices, page::*, params, ActionLink, Alert, BackLink, Badge, BadgeKind, Button, ButtonVariant,
    Card, CommitOutcome, CommitStates, CommitStatus, ConfirmDialog, Fact, Facts, Field, FlashGroup,
    Form, Header, Html, Icon, InlineChoice, InlineEdit, InlineField, InlineLongText, InputKind,
    Modal, ModalWidth, PageVariant, RecordPicker, SectionHeading, StatusKind, NO_FLASH,
};
use serde_json::{json, Value};
use series::{series_dialog, SeriesForm};
use std::collections::HashMap;

const FORBIDDEN: &str = "change this activity";
const PRIVATE: &str = "Creator, assignee, invited colleagues and people who oversee activities";
const SHARED: &str = "Also readers of the related record";
/// Long text in the series dialog posts up to this many characters.
const LIMIT: usize = 10_000;

#[derive(Template)]
#[template(path = "activities_detail.html")]
struct View<'a> {
    id: &'a str,
    body: Html,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Confirm {
    Delete,
}

pub(crate) struct Detail {
    pages: Pages,
    id: i64,
    framed: bool,
    zone: BrowserZone,
    statuses: CommitStates,
    // Freeze the version shown when the picker opens, even across live refreshes.
    assignee_version: i64,
    assignee_search: Option<String>,
    confirm: Option<Confirm>,
    invite_modal: Option<InviteModal>,
    dialog: Option<Dialog>,
    query: String,
    hits: Vec<Hit>,
    guest_query: String,
    guest_hits: Vec<Hit>,
    guest_email: String,
    /// The Change series dialog, when open.
    series_form: Option<SeriesForm>,
    /// The Create person dialog for an address guest, when open.
    person_dialog: Option<PersonDialog>,
    /// The Delete dialog of an occurrence (which ones to delete), when
    /// open, with what the last attempt refused.
    /// The Delete dialog of an occurrence of a series: the version the
    /// occurrence had when it opened, and the last refusal.
    delete_dialog: Option<(i64, Vec<String>)>,
    flash: Option<(StatusKind, String)>,
}

impl Detail {
    pub async fn new(db: &Db, pages: Pages, scope: &Scope, id: i64, framed: bool) -> Result<Self> {
        // The page opens only for an activity the reader may see.
        pages.activities.get(db, scope, id).await?;
        Ok(Self {
            pages,
            id,
            framed,
            zone: BrowserZone::new(),
            statuses: CommitStates::default(),
            assignee_version: 0,
            assignee_search: None,
            confirm: None,
            invite_modal: None,
            dialog: None,
            query: String::new(),
            hits: Vec::new(),
            guest_query: String::new(),
            guest_hits: Vec::new(),
            guest_email: String::new(),
            series_form: None,
            person_dialog: None,
            delete_dialog: None,
            flash: None,
        })
    }

    /// A refused contract call as one sentence for the flash.
    fn refused(refusal: Refusal) -> String {
        match refusal {
            Refusal::Fields(fields) => sentences(&fields),
            Refusal::Message(message) => message,
        }
    }

    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        let client = db.get().await?;
        let words = bilibi_grid::RecordWords::load(&**client, scope, "activities").await?;
        db.release();

        let clock = Clock::new(db, &self.pages, scope, self.zone.zone.as_deref()).await?;
        let (a, guests, check) = self
            .pages
            .activities
            .record_with_availability(db, scope, self.id)
            .await?;
        let editable = self.pages.activities.may_edit(db, scope, &a).await?;
        if !editable {
            self.assignee_search = None;
        }
        if self.assignee_search.is_none() {
            self.assignee_version = a.version;
        }
        let series = self.pages.activities.series(db, scope, &a).await?;
        let mut actions = Html::EMPTY;
        if editable && !a.is_closed() && a.shape().closing().is_some() {
            actions.push(&render(Button {
                id: "activity-close",
                button_type: "button",
                event: "close",
                working: "Saving…",
                variant: ButtonVariant::Primary,
                body: Html::text("Mark done"),
                ..Button::default()
            })?);
            let may_create = self.pages.activities.may_create(db, scope).await?;
            let can_file = super::company::may_file(db, scope, may_create).await?;
            if can_file {
                actions.push(&render(Button {
                    id: "activity-close-and-new",
                    button_type: "button",
                    event: "close_and_new",
                    working: "Saving…",
                    body: Html::text("Mark done and create new"),
                    ..Button::default()
                })?);
            }
        }
        if editable && a.is_closed() && a.shape().opening().is_some() {
            actions.push(&render(Button {
                id: "activity-reopen",
                button_type: "button",
                event: "reopen",
                working: "Reopening…",
                variant: ButtonVariant::Primary,
                body: Html::text("Reopen"),
                ..Button::default()
            })?);
        }
        let ahead = a.starts_at.is_some_and(|at| at > jiff::Timestamp::now());
        if editable && a.shape().timed() && !a.is_closed() && ahead {
            actions.push(&render(Button {
                id: "activity-send-invites",
                button_type: "button",
                event: "request_send_invites",
                body: Html::text("Send invites"),
                ..Button::default()
            })?);
        }
        if editable && series.is_some() {
            actions.push(&render(Button {
                id: "activity-series-edit",
                button_type: "button",
                event: "request_series_edit",
                body: Html::text("Change series"),
                ..Button::default()
            })?);
        }
        if editable {
            actions.push(&render(Button {
                id: "activity-delete",
                button_type: "button",
                event: "request_delete",
                variant: ButtonVariant::Danger,
                body: Html::text("Delete"),
                ..Button::default()
            })?);
        }
        actions.push(&render(BackLink {
            href: crate::contributions::CALENDAR_ADDRESS,
            id: "activity-back",
            title: "Back to calendar",
            ..BackLink::default()
        })?);
        let mut flash = NO_FLASH;
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => flash.success = message,
                _ => flash.error = message,
            }
        }
        let mut body = render(FlashGroup {
            id: "activity-flash",
            flash,
        })?;
        body.push(&render(Header {
            title: Html::text(&a.title),
            actions,
            ..Header::default()
        })?);
        let mut notice = Html::EMPTY;
        match &check {
            Ok(availability) => {
                let busy = availability.values().filter(|diary| diary.busy).count();
                if busy > 0 {
                    let label = if busy == 1 {
                        "1 guest busy".to_owned()
                    } else {
                        format!("{busy} guests busy")
                    };
                    notice = render(ActionLink {
                        id: "activity-busy-guests",
                        title: "See busy guests",
                        href: "#activity-guests",
                        body: Html::text(&label),
                        ..ActionLink::default()
                    })?;
                }
            }
            Err(Error::Forbidden) => {}
            Err(_) => {
                notice = Html::text("We couldn’t check this time. ");
                notice.push(&render(Button {
                    id: "activity-retry-availability",
                    button_type: "button",
                    event: "retry_availability",
                    working: "Checking…",
                    body: Html::text("Retry"),
                    ..Button::default()
                })?);
            }
        }
        if !notice.is_empty() {
            body.push(&render(Alert {
                kind: StatusKind::Warning,
                id: "activity-conflicts",
                class: "ui-after",
                body: notice,
            })?);
        }
        let site_off = crate::reminders::wants_site_reminder(&a)
            && !self
                .pages
                .activities
                .site_reminders_on(&**db.get().await?, scope.tenant())
                .await?;
        if site_off {
            body.push(&render(Alert {
                kind: StatusKind::Warning,
                id: "activity-reminders-off",
                class: "ui-after",
                body: Html::text(crate::reminders::SITE_OFF),
            })?);
        }
        let mut details = render(SectionHeading {
            id: "activity-details-heading",
            title: "Details",
            ..SectionHeading::default()
        })?;
        details.push(
            &self
                .facts(db, scope, &words, &clock, &a, series.as_ref(), editable)
                .await?,
        );
        body.push(&render(Card {
            id: "activity-details",
            role: "region",
            labelledby: "activity-details-heading",
            body: details,
            ..Card::default()
        })?);
        let mut text = render(SectionHeading {
            id: "activity-text-heading",
            title: "Description",
            ..SectionHeading::default()
        })?;
        let mut long = vec![(
            "Description",
            "activity-fact-description",
            render(InlineLongText {
                field: self
                    .inline(
                        &words,
                        &a,
                        "description",
                        a.description.clone().unwrap_or_default(),
                        editable,
                    )
                    .allow_empty(),
                rows: 4,
            })?,
        )];
        if a.shape() != Shape::Note {
            long.push((
                "Internal notes",
                "activity-fact-internal-notes",
                render(InlineLongText {
                    field: self
                        .inline(
                            &words,
                            &a,
                            "internal_notes",
                            a.internal_notes.clone().unwrap_or_default(),
                            editable,
                        )
                        .allow_empty()
                        .hint("Never sent to guests."),
                    rows: 3,
                })?,
            ));
        }
        text.push(&render(Facts {
            id: "activity-text-facts",
            items: long
                .into_iter()
                .map(|(title, id, value)| Fact { title, id, value })
                .collect(),
        })?);
        body.push(&render(Card {
            id: "activity-text",
            class: "ui-before",
            role: "region",
            labelledby: "activity-text-heading",
            body: text,
            ..Card::default()
        })?);
        body.push(&self.related(db, scope, &words, &a, editable).await?);
        let emails = self
            .pages
            .activities
            .guest_emails(db, scope, &guests)
            .await?;
        // An address guest nobody in People has: the panel offers to create them.
        let mut creatable = std::collections::HashSet::new();
        if editable {
            for guest in guests
                .iter()
                .filter(|g| g.user_id.is_none() && g.person.is_none())
            {
                if let Some(email) = &guest.email {
                    if self
                        .pages
                        .activities
                        .may_create_person_for(db, scope, email)
                        .await?
                    {
                        creatable.insert(guest.id);
                    }
                }
            }
        }
        let latest_attempts = self
            .pages
            .activities
            .latest_invitation_attempts(db, scope, a.id)
            .await?;
        body.push(
            &self
                .guests(
                    db,
                    scope,
                    &a,
                    (&guests, check.as_ref().ok()),
                    (&emails, &creatable, &latest_attempts),
                    &clock,
                    editable,
                )
                .await?,
        );
        if let Some(Confirm::Delete) = self.confirm {
            let consequence = format!("“{}” will be deleted.", a.title);
            let dialog = ConfirmDialog {
                id: "activity-confirm",
                consequence: &consequence,
                detail: "It disappears from every list and record page.",
                confirm: "Delete",
                working: "Deleting…",
                confirm_event: "delete",
                cancel_event: "cancel_confirm",
            };
            body.push(&render(dialog.destructive())?);
        }
        if let (Some(modal), true) = (&self.invite_modal, editable) {
            body.push(&modal.render(db, &self.pages, scope).await?);
        }
        if let Some(dialog) = &self.dialog {
            body.push(&dialog.render(
                &self.pages,
                scope,
                &words,
                "activity-new",
                "close_modal",
                self.framed,
            )?);
        }
        if let (Some(form), true) = (&self.series_form, editable) {
            body.push(&series_dialog(&a, form)?);
        }
        if let (Some((_, errors)), true) = (&self.delete_dialog, editable) {
            body.push(&series_delete::dialog(&a.title, errors, true)?);
        }
        if let (Some(dialog), true) = (&self.person_dialog, editable) {
            body.push(&guest_person::dialog(dialog)?);
        }
        let region = render(Region {
            id: "activity-region",
            target: false,
            timezone_request: self.zone.request(),
            body,
        })?;
        let id = self.id.to_string();
        let html = render(bilibi_ui::Page {
            id: "activity-detail",
            variant: PageVariant::Detail,
            body: render(View {
                id: &id,
                body: region,
            })?,
            ..bilibi_ui::Page::default()
        })?
        .to_string();
        Ok(LiveBody {
            html,
            rows: 1,
            ..LiveBody::default()
        })
    }
}

impl LiveState<Scope, Error> for Detail {
    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![self.pages.activities.subscribe()]
    }

    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(value) = request.input {
                if let Some(body) = self
                    .handle(request.db, request.scope, request.credential, value)
                    .await?
                {
                    return Ok(body);
                }
            }
            self.view(request.db, request.scope).await
        })
    }
}

/// An error list above a dialog's fields.
pub(super) fn dialog_errors(id: &str, errors: &[String]) -> Result<Html> {
    if errors.is_empty() {
        return Ok(Html::EMPTY);
    }
    render(Alert {
        kind: StatusKind::Error,
        id,
        class: "mb-2",
        body: Html::text(&errors.join(" ")),
    })
}
