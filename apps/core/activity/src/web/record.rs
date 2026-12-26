//! `/activities/{id}`: one activity, read first and edited in place, with
//! its guests (add, remove, answers, Send invites) and a warning when its
//! time overlaps another call or meeting of the same people. Delete and Send
//! invites ask first; Mark done closes immediately; every write calls its
//! contract through `PageContracts`. An occurrence of a repeating series is
//! edited in place on its own (an exception); Change series reaches it and
//! the later ones, or all of them, and Delete asks which.
use super::{
    event, field_of,
    form::Dialog,
    guest_person::{self, PersonDialog},
    icon, label, refusal, reminder_choices, render, sentences, series_delete, status_badge,
    BrowserZone, Clock, Pages, Refusal, Region, DONE_FAILED, DONE_FORBIDDEN, FIELDS,
};
use crate::{Activity, Direction, GuestRow, Priority, Reference, Response, Shape};
use askama::Template;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_records::{Hit, Resolved};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    choices, forbidden, page::*, params, ActionLink, Alert, BackLink, Badge, BadgeKind, Button,
    ButtonVariant, Card, CommitOutcome, CommitStates, CommitStatus, ConfirmDialog, Fact, Facts,
    Field, FlashGroup, Form, Header, Html, Icon, InlineChoice, InlineEdit, InlineField,
    InlineLongText, InputKind, Modal, ModalWidth, PageVariant, RecordPicker, SectionHeading,
    StatusKind, NO_FLASH,
};
use serde_json::{json, Value};
use std::collections::HashMap;

const FORBIDDEN: &str = "change this activity";
const PRIVATE: &str = "People taking part";
const SHARED: &str = "Also readers of the related record";
/// Long text in the series dialog posts up to this many characters.
const LIMIT: usize = 10_000;

/// The Change series dialog: which occurrences, the values to give them,
/// and what the last save refused.
struct SeriesForm {
    clock: Clock,
    values: HashMap<String, String>,
    errors: Vec<String>,
}
impl SeriesForm {
    fn new(a: &Activity, clock: &Clock) -> Self {
        let values = HashMap::from([
            ("apply".to_owned(), "following".to_owned()),
            ("title".to_owned(), a.title.clone()),
            ("starts_at".to_owned(), clock.local(a.starts_at)),
            ("ends_at".to_owned(), clock.local(a.ends_at)),
            ("due_at".to_owned(), clock.local(a.due_at)),
            (
                "location".to_owned(),
                a.location.clone().unwrap_or_default(),
            ),
            (
                "description".to_owned(),
                a.description.clone().unwrap_or_default(),
            ),
        ]);
        Self {
            clock: clock.clone(),
            values,
            errors: Vec::new(),
        }
    }
    fn value(&self, key: &str) -> &str {
        self.values.get(key).map_or("", String::as_str)
    }
    /// The patch: only the values that differ from this occurrence's.
    fn patch(&self, a: &Activity) -> std::result::Result<Value, Vec<String>> {
        let mut patch = json!({});
        let mut errors = Vec::new();
        let title = self.value("title").trim();
        if title != a.title {
            patch["title"] = json!(title);
        }
        let keys: &[&str] = match a.shape() {
            Shape::Call | Shape::Meeting => &["starts_at", "ends_at"],
            Shape::Task => &["due_at"],
            Shape::Note => &[],
        };
        for key in keys {
            let stored = match *key {
                "starts_at" => a.starts_at,
                "ends_at" => a.ends_at,
                _ => a.due_at,
            };
            match self.clock.parse(self.value(key)) {
                Ok(at) if at != stored => {
                    patch[*key] = json!(at.map(|t| t.to_string()).unwrap_or_default())
                }
                Ok(_) => {}
                Err(()) => errors.push(bilibi_ui::error_sentence(
                    label(key),
                    "is not a date and time",
                )),
            }
        }
        for (key, stored) in [
            ("location", a.location.as_deref()),
            ("description", a.description.as_deref()),
        ] {
            if key == "location" && a.shape() != Shape::Meeting {
                continue;
            }
            let value = self.value(key).trim();
            if value != stored.unwrap_or_default() {
                patch[key] = json!(value);
            }
        }
        if !errors.is_empty() {
            return Err(errors);
        }
        if patch.as_object().is_none_or(|p| p.is_empty()) {
            return Err(vec!["Change at least one value first.".to_owned()]);
        }
        Ok(patch)
    }
}

#[derive(Template)]
#[template(path = "activities_detail.html")]
struct View<'a> {
    id: &'a str,
    body: Html,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Confirm {
    Delete,
    SendInvites,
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

    /// Change series: the dialog's values to this occurrence and the later
    /// ones, or to all of them.
    async fn update_series(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let form = params::form_values_checked(value, "series", LIMIT).map_err(Error::refused)?;
        let Some(dialog) = &mut self.series_form else {
            return Ok(());
        };
        for (key, value) in form {
            dialog.values.insert(key, value);
        }
        let a = self.pages.activities.get(db, scope, self.id).await?;
        let patch = match dialog.patch(&a) {
            Ok(patch) => patch,
            Err(errors) => {
                dialog.errors = errors;
                return Ok(());
            }
        };
        let apply = match dialog.value("apply") {
            "all" => "all",
            _ => "following",
        };
        let input = json!({"id": self.id, "version": a.version, "apply": apply, "patch": patch});
        match self
            .submit(
                db,
                scope,
                credential,
                "update_series",
                "core.activity.update_series",
                input,
            )
            .await?
        {
            Ok(result) => {
                let count = result["result"]["updated"].as_array().map_or(0, Vec::len);
                self.series_form = None;
                self.flash = Some((
                    StatusKind::Success,
                    match count {
                        1 => "1 occurrence changed.".to_owned(),
                        n => format!("{n} occurrences changed."),
                    },
                ));
            }
            Err(refusal) => {
                if let Some(dialog) = &mut self.series_form {
                    dialog.errors = vec![Self::refused(refusal)];
                }
            }
        }
        Ok(())
    }

    /// Delete on an occurrence: only it, it and the later ones, or all.
    async fn delete_series(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<Option<LiveBody>> {
        // The version the dialog opened with: an edit made since is refused.
        let Some((version, _)) = self.delete_dialog else {
            return Ok(None);
        };
        let form = params::form_values_checked(value, "delete", params::FIELD_LIMIT)
            .map_err(Error::refused)?;
        let apply = form.get("apply").map_or("one", String::as_str);
        let outcome = match apply {
            "following" | "all" => self
                .submit(
                    db,
                    scope,
                    credential,
                    "delete_series",
                    "core.activity.delete_series",
                    json!({"id": self.id, "version": version, "apply": apply}),
                )
                .await?
                .map(|result| result["result"]["deleted"].as_array().map_or(0, Vec::len)),
            _ => self
                .submit(
                    db,
                    scope,
                    credential,
                    "delete_series",
                    "core.activity.delete",
                    json!({"id": self.id, "version": version}),
                )
                .await?
                .map(|_| 1),
        };
        match outcome {
            Ok(count) => Ok(Some(LiveBody {
                redirect: Some("/activities".into()),
                flash: Some((StatusKind::Success, series_delete::deleted(count))),
                ..LiveBody::default()
            })),
            Err(refusal) => {
                let message = series_delete::refused(Self::refused(refusal));
                self.delete_dialog = Some((version, vec![message]));
                Ok(None)
            }
        }
    }

    /// A refused contract call as one sentence for the flash.
    fn refused(refusal: Refusal) -> String {
        match refusal {
            Refusal::Fields(fields) => sentences(&fields),
            Refusal::Message(message) => message,
        }
    }

    /// Adds a guest (`pick_guest`: a person; `add_guest_email`: an address).
    async fn add_guest(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        guest: Value,
    ) -> Result<()> {
        match self
            .submit(
                db,
                scope,
                credential,
                event,
                "core.activity.add_guest",
                json!({"id": self.id, "guest": guest}),
            )
            .await?
        {
            Ok(_) => {
                self.guest_query.clear();
                self.guest_hits.clear();
                self.guest_email.clear();
                self.flash = Some((StatusKind::Success, "Guest added.".into()));
            }
            Err(refusal) => self.flash = Some((StatusKind::Error, Self::refused(refusal))),
        }
        Ok(())
    }

    async fn submit(
        &self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        contract: &'static str,
        input: Value,
    ) -> Result<std::result::Result<Value, Refusal>> {
        let call = self.pages.call(scope, credential, event, contract);
        let (forbidden, failed) = if contract == "core.activity.close" {
            (DONE_FORBIDDEN, DONE_FAILED)
        } else {
            (FORBIDDEN, "The change was not saved. Try again.")
        };
        match self.pages.contracts.submit(db, &call, input).await {
            Ok(value) => Ok(Ok(value)),
            Err(error) => Ok(Err(refusal(error, forbidden, failed)?)),
        }
    }

    /// One field's save: the patch for that field alone.
    async fn save_field(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let field = value["field"].as_str().ok_or(Error::Invalid)?;
        if !FIELDS.iter().any(|(key, _)| *key == field)
            || value["id"].as_str() != Some(&self.id.to_string())
        {
            return Err(Error::Invalid);
        }
        let submitted = value["value"].as_str().ok_or(Error::Invalid)?;
        let version = value["version"]
            .as_str()
            .and_then(|v| v.parse::<i64>().ok())
            .ok_or(Error::Invalid)?;
        let mut patch = json!({});
        match field {
            "starts_at" | "ends_at" | "due_at" | "start_at" => match Clock::parse_in_zone(
                value["timezone"].as_str().unwrap_or_default(),
                submitted,
            ) {
                Ok(time) => patch[field] = json!(time.map(|t| t.to_string()).unwrap_or_default()),
                Err(()) => {
                    self.statuses.put(
                        field,
                        CommitStatus::refusal(label(field), submitted, &["is not a date and time"]),
                    );
                    return Ok(());
                }
            },
            "shared" => patch["shared"] = json!(submitted == "shared"),
            "reminders" => match reminder_choices::parse(submitted) {
                Some(Some(minutes)) => patch["reminder_minutes"] = json!(minutes),
                Some(None) => patch["reminder_minutes_default"] = json!(true),
                None => return Err(Error::Invalid),
            },
            "reminder_email" => match reminder_choices::parse_email(submitted) {
                Some(email) => patch["reminder_email"] = json!(email),
                None => return Err(Error::Invalid),
            },
            "assignee" => {
                let user = if submitted == "me" {
                    scope.user()
                } else {
                    submitted.parse::<i64>().map_err(|_| Error::Invalid)?
                };
                patch["assignee_user_id"] = json!(user);
            }
            _ => patch[field] = json!(submitted),
        }
        let status = match self
            .submit(
                db,
                scope,
                credential,
                "save_field",
                "core.activity.update",
                json!({"id": self.id, "version": version, "patch": patch}),
            )
            .await?
        {
            Ok(_) => CommitStatus::Saved,
            Err(Refusal::Fields(fields)) if fields.keys().all(|path| field_of(path) == field) => {
                let reasons: Vec<&str> = fields.values().flatten().map(String::as_str).collect();
                CommitStatus::refusal(label(field), submitted, &reasons)
            }
            // A rule on another field (Held on a call that has not ended)
            // names that field.
            Err(Refusal::Fields(fields)) => CommitStatus::Error(sentences(&fields)),
            Err(Refusal::Message(message)) => CommitStatus::Error(message),
        };
        self.statuses.put(field, status);
        Ok(())
    }

    /// Points the activity at another record (`pick_related`), or at none
    /// (`clear_related`).
    async fn save_related(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        related: Option<Reference>,
    ) -> Result<()> {
        let activity = self.pages.activities.get(db, scope, self.id).await?;
        let related = related.map_or(
            json!({"kind": "", "id": ""}),
            |r| json!({"kind": r.kind, "id": r.id}),
        );
        let status = match self
            .submit(
                db,
                scope,
                credential,
                event,
                "core.activity.update",
                json!({"id": self.id, "version": activity.version, "patch": {"related": related}}),
            )
            .await?
        {
            Ok(_) => {
                self.query.clear();
                self.hits.clear();
                CommitStatus::Saved
            }
            Err(Refusal::Fields(fields)) => CommitStatus::Error(
                fields
                    .values()
                    .flatten()
                    .map(|m| bilibi_ui::error_sentence("Related to", m))
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            Err(Refusal::Message(message)) => CommitStatus::Error(message),
        };
        self.statuses.put("related", status);
        Ok(())
    }

    async fn handle(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<Option<LiveBody>> {
        let name = event(value)?;
        if Dialog::event(
            &mut self.dialog,
            db,
            &self.pages,
            scope,
            credential,
            name,
            value,
        )
        .await?
        {
            return Ok(None);
        }
        match name {
            "browser_timezone" => self.zone.accept(value),
            "open_assignee" => self.assignee_search = Some(String::new()),
            "search_assignee" => {
                if let Some(query) = &mut self.assignee_search {
                    let form =
                        params::form_values_checked(value, "staff", bilibi_user::STAFF_SEARCH_MAX)
                            .map_err(Error::refused)?;
                    *query = form.get("search").cloned().unwrap_or_default();
                }
            }
            "cancel_assignee" => self.assignee_search = None,
            "save_field" if value.get("record").is_some() => {
                if self.assignee_search.take().is_some() {
                    let pick = json!({"id": self.id.to_string(), "field": "assignee",
                        "version": self.assignee_version.to_string(), "value": value["record"]});
                    self.save_field(db, scope, credential, &pick).await?;
                }
            }
            // Every render checks the current diary again.
            "retry_availability" => {}
            "save_field" => self.save_field(db, scope, credential, value).await?,
            "respond" => {
                let form = params::form_values_checked(value, "answer", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let guest = form
                    .get("guest")
                    .and_then(|v| v.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                let response = form
                    .get("response")
                    .and_then(|v| Response::parse(v))
                    .ok_or(Error::Invalid)?;
                let key = format!("response-{guest}");
                let status = match self
                    .submit(
                        db,
                        scope,
                        credential,
                        "respond",
                        "core.activity.respond",
                        json!({"id": self.id, "guest_id": guest, "response": response.code()}),
                    )
                    .await?
                {
                    Ok(_) => CommitStatus::Saved,
                    Err(refusal) => CommitStatus::Error(Self::refused(refusal)),
                };
                self.statuses.put(&key, status);
            }
            "guest_change" => {
                let form = params::form_values_checked(value, "guest", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.guest_email = form
                    .get("email")
                    .cloned()
                    .unwrap_or_default()
                    .chars()
                    .take(254)
                    .collect();
                let query: String = form
                    .get("person_search")
                    .cloned()
                    .unwrap_or_default()
                    .chars()
                    .take(100)
                    .collect();
                if query != self.guest_query {
                    self.guest_query = query;
                    self.guest_hits = if self.guest_query.trim().is_empty() {
                        Vec::new()
                    } else {
                        self.pages
                            .records
                            .search(db, scope, &["person"], &self.guest_query)
                            .await?
                    };
                }
            }
            "pick_guest" => {
                let person = value["record"]
                    .as_str()
                    .and_then(|v| v.strip_prefix("person:"))
                    .and_then(|v| v.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                self.add_guest(db, scope, credential, name, json!({"person_id": person}))
                    .await?;
            }
            "clear_guest" => {
                self.guest_query.clear();
                self.guest_hits.clear();
            }
            "add_guest_email" => {
                let form = params::form_values_checked(value, "guest", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let email = form.get("email").cloned().unwrap_or_default();
                if email.trim().is_empty() {
                    self.flash = Some((
                        StatusKind::Error,
                        "Enter an email address, or find a person to add.".into(),
                    ));
                } else {
                    self.guest_email = email.clone();
                    self.add_guest(db, scope, credential, name, json!({"email": email.trim()}))
                        .await?;
                }
            }
            "request_person" => {
                let guest = value["guest"]
                    .as_str()
                    .and_then(|v| v.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                let rows = self.pages.activities.guests(db, scope, self.id).await?;
                let email = rows
                    .iter()
                    .find(|g| g.id == guest && g.user_id.is_none() && g.person.is_none())
                    .and_then(|g| g.email.clone())
                    .ok_or(Error::Invalid)?;
                self.person_dialog = Some(PersonDialog {
                    guest,
                    email,
                    name: String::new(),
                    errors: Vec::new(),
                });
            }
            "cancel_person" => self.person_dialog = None,
            "create_person" => {
                let form = params::form_values_checked(value, "person", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let Some(dialog) = &mut self.person_dialog else {
                    return Ok(None);
                };
                dialog.name = form.get("name").cloned().unwrap_or_default();
                let input = json!({"id": self.id, "guest_id": dialog.guest, "name": dialog.name});
                match self
                    .submit(
                        db,
                        scope,
                        credential,
                        name,
                        "core.activity.create_person_guest",
                        input,
                    )
                    .await?
                {
                    Ok(_) => {
                        self.person_dialog = None;
                        self.flash = Some((
                            StatusKind::Success,
                            "Person created; they are on the guest list in place of the address."
                                .into(),
                        ));
                    }
                    Err(refusal) => {
                        if let Some(dialog) = &mut self.person_dialog {
                            dialog.errors = vec![Self::refused(refusal)];
                        }
                    }
                }
            }
            "remove_guest" => {
                let guest = value["guest"]
                    .as_str()
                    .and_then(|v| v.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                match self
                    .submit(
                        db,
                        scope,
                        credential,
                        name,
                        "core.activity.remove_guest",
                        json!({"id": self.id, "guest_id": guest}),
                    )
                    .await?
                {
                    Ok(_) => self.flash = Some((StatusKind::Success, "Guest removed.".into())),
                    Err(refusal) => self.flash = Some((StatusKind::Error, Self::refused(refusal))),
                }
            }
            "request_send_invites" => self.confirm = Some(Confirm::SendInvites),
            "send_invites" => {
                if self.confirm.take() != Some(Confirm::SendInvites) {
                    return Ok(None);
                }
                match self
                    .submit(
                        db,
                        scope,
                        credential,
                        name,
                        "core.activity.send_invites",
                        json!({"id": self.id}),
                    )
                    .await?
                {
                    Ok(result) => {
                        let emailed = result["result"]["emailed"].as_u64().unwrap_or(0);
                        let told = result["result"]["notified_in_bell"].as_u64().unwrap_or(0);
                        self.flash = Some((
                            StatusKind::Success,
                            format!("Invitations sent: {told} in the bell, {emailed} by email."),
                        ));
                    }
                    Err(Refusal::Message(message)) if message == forbidden(FORBIDDEN) => {
                        self.flash = Some((StatusKind::Error, forbidden("send these invitations")))
                    }
                    Err(refusal) => self.flash = Some((StatusKind::Error, Self::refused(refusal))),
                }
            }
            "related_change" => {
                let form = params::form_values_checked(value, "related", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let query: String = form
                    .get("record_search")
                    .cloned()
                    .unwrap_or_default()
                    .chars()
                    .take(100)
                    .collect();
                if query != self.query {
                    self.query = query;
                    self.hits = if self.query.trim().is_empty() {
                        Vec::new()
                    } else {
                        self.pages
                            .records
                            .search(
                                db,
                                scope,
                                &super::related_kinds(&self.pages.records),
                                &self.query,
                            )
                            .await?
                    };
                }
            }
            "pick_related" => {
                let (kind, id) = value["record"]
                    .as_str()
                    .and_then(|v| v.split_once(':'))
                    .ok_or(Error::Invalid)?;
                self.save_related(db, scope, credential, name, Some(Reference::new(kind, id)))
                    .await?;
            }
            "clear_related" => self.save_related(db, scope, credential, name, None).await?,
            "reopen" => {
                self.flash = Some(
                    match super::reopen_activity(
                        db,
                        &self.pages,
                        scope,
                        credential,
                        &json!({"id": self.id.to_string()}),
                    )
                    .await?
                    {
                        Ok(message) => (StatusKind::Success, message),
                        Err(message) => (StatusKind::Error, message),
                    },
                );
            }
            "request_delete" => {
                let a = self.pages.activities.get(db, scope, self.id).await?;
                if a.series_id.is_some() {
                    self.delete_dialog = Some((a.version, Vec::new()));
                } else {
                    self.confirm = Some(Confirm::Delete);
                }
            }
            "cancel_delete_series" => self.delete_dialog = None,
            "delete_series" => {
                if let Some(body) = self.delete_series(db, scope, credential, value).await? {
                    return Ok(Some(body));
                }
            }
            "request_series_edit" => {
                let a = self.pages.activities.get(db, scope, self.id).await?;
                let clock = Clock::new(db, &self.pages, scope, self.zone.zone.as_deref()).await?;
                if a.series_id.is_some() {
                    self.series_form = Some(SeriesForm::new(&a, &clock));
                }
            }
            "cancel_series" => self.series_form = None,
            "update_series" => self.update_series(db, scope, credential, value).await?,
            "cancel_confirm" => self.confirm = None,
            "close" | "close_and_new" => {
                let and_new = name == "close_and_new";
                if and_new {
                    let companies = super::company::writable_companies(db, scope).await?;
                    if companies.is_empty() {
                        self.flash = Some((StatusKind::Error, super::NO_DESK.into()));
                        return Ok(None);
                    }
                }
                let activity = self.pages.activities.get(db, scope, self.id).await?;
                let input = json!({"id": self.id, "version": activity.version});
                match self
                    .submit(db, scope, credential, name, "core.activity.close", input)
                    .await?
                {
                    Ok(_) => {
                        self.flash = Some((
                            StatusKind::Success,
                            format!("“{}” marked done.", activity.title),
                        ));
                        if and_new {
                            let clock =
                                Clock::new(db, &self.pages, scope, self.zone.zone.as_deref())
                                    .await?;
                            let copy = self.pages.activities.follow_up(db, scope, self.id).await?;
                            self.dialog = Some(
                                Dialog::from_draft(db, &self.pages, scope, &clock, &copy).await?,
                            );
                        }
                    }
                    Err(Refusal::Fields(fields)) => {
                        self.flash = Some((StatusKind::Error, sentences(&fields)))
                    }
                    Err(Refusal::Message(message)) => {
                        self.flash = Some((StatusKind::Error, message))
                    }
                }
            }
            "delete" => {
                if self.confirm.take() != Some(Confirm::Delete) {
                    return Ok(None);
                }
                let activity = self.pages.activities.get(db, scope, self.id).await?;
                let input = json!({"id": self.id, "version": activity.version});
                match self
                    .submit(db, scope, credential, name, "core.activity.delete", input)
                    .await?
                {
                    Ok(_) => {
                        return Ok(Some(LiveBody {
                            redirect: Some("/activities".into()),
                            flash: Some((StatusKind::Success, "Activity deleted.".into())),
                            ..LiveBody::default()
                        }));
                    }
                    Err(Refusal::Fields(fields)) => {
                        self.flash = Some((StatusKind::Error, sentences(&fields)))
                    }
                    Err(Refusal::Message(message)) => {
                        self.flash = Some((StatusKind::Error, message))
                    }
                }
            }
            "close_modal" => self.dialog = None,
            "save_event" => {
                let pages = self.pages.shared();
                let Some(dialog) = &mut self.dialog else {
                    return Ok(None);
                };
                if dialog.submit_event() != name {
                    return Err(Error::Invalid);
                }
                if let Some(id) = dialog.submit(db, &pages, scope, credential, value).await? {
                    let message = dialog.created_message();
                    self.dialog = None;
                    return Ok(Some(LiveBody {
                        redirect: Some(format!("/activities/{id}")),
                        flash: Some((StatusKind::Success, message)),
                        ..LiveBody::default()
                    }));
                }
            }
            "clear-flash" => self.flash = None,
            _ => return Err(Error::Invalid),
        }
        Ok(None)
    }

    fn inline(
        &self,
        words: &bilibi_grid::RecordWords,
        a: &Activity,
        key: &str,
        value: impl Into<String>,
        editable: bool,
    ) -> InlineField {
        let mut field = InlineField::new(
            format!("activity-{}", key.replace('_', "-")),
            key,
            format!(
                "Edit {}",
                words
                    .field(
                        match key {
                            "title" => "subject",
                            "outcome" => "call_outcome",
                            "assignee" => "assignee_user_id",
                            _ => key,
                        },
                        label(key)
                    )
                    .to_lowercase()
            ),
            value,
        )
        .version(a.version)
        .status(self.statuses.get(key));
        field.id_value = a.id.to_string();
        if !editable {
            field = field.readonly();
        }
        field
    }
    fn choice(
        &self,
        words: &bilibi_grid::RecordWords,
        a: &Activity,
        key: &str,
        current: (&str, &str),
        options: &[(&str, &str)],
        editable: bool,
    ) -> Result<Html> {
        let field = self.inline(words, a, key, current.0, editable);
        let editor = render(
            Field::named(key)
                .id(format!("activity-{}-editor", key.replace('_', "-")))
                .label_class("sr-only")
                .label(words.field(
                    match key {
                        "title" => "subject",
                        "outcome" => "call_outcome",
                        "assignee" => "assignee_user_id",
                        _ => key,
                    },
                    label(key),
                ))
                .kind(InputKind::Select)
                .value(current.0)
                .options(choices(options)),
        )?;
        render(InlineChoice {
            field,
            display: Html::text(current.1),
            editor,
        })
    }
    fn time(
        &self,
        words: &bilibi_grid::RecordWords,
        clock: &Clock,
        a: &Activity,
        key: &str,
        at: Option<jiff::Timestamp>,
        editable: bool,
    ) -> Result<Html> {
        let mut field = self
            .inline(words, a, key, clock.local(at), editable)
            .input_type("datetime-local");
        field.comparison_value = Some(at.map(|at| at.to_string()).unwrap_or_default());
        field.timezone = if clock.ready {
            clock.zone.clone()
        } else {
            String::new()
        };
        field.display_html = Some(match at {
            Some(at) => clock.time("", at)?,
            None => Html::text(field.display()),
        });
        if matches!(key, "due_at" | "start_at") {
            field = field.allow_empty();
        }
        render(InlineEdit { field })
    }

    async fn facts(
        &self,
        db: &Db,
        scope: &Scope,
        words: &bilibi_grid::RecordWords,
        clock: &Clock,
        a: &Activity,
        series: Option<&crate::Series>,
        editable: bool,
    ) -> Result<Html> {
        let names = self
            .pages
            .names(db, scope, &[a.assignee_user_id, a.created_by])
            .await?;
        let name = |id: i64| names.get(&id).cloned().unwrap_or_default();
        let soon = self.pages.activities.imminent_window(db, scope).await?;
        let mut items: Vec<(&str, String, Html)> = Vec::new();
        items.push((
            "Subject",
            "title".into(),
            render(InlineEdit {
                field: self.inline(words, a, "title", a.title.clone(), editable),
            })?,
        ));
        let mut kind = render(Icon {
            name: icon(a.shape()),
            class: "size-4",
        })?;
        kind.push(&Html::text(&format!(" {}", a.shape().label())));
        items.push(("Kind", "kind".into(), kind));
        if let Some(status) = a.status {
            let options: Vec<(&str, &str)> = a
                .shape()
                .statuses()
                .iter()
                .map(|s| (s.label(), s.code()))
                .collect();
            let field = self.inline(words, a, "status", status.code(), editable);
            let editor = render(
                Field::named("status")
                    .id("activity-status-editor")
                    .label_class("sr-only")
                    .label(words.field("status", "Status"))
                    .kind(InputKind::Select)
                    .value(status.code())
                    .options(choices(&options)),
            )?;
            items.push((
                "Status",
                "status".into(),
                render(InlineChoice {
                    field,
                    display: status_badge(a, soon)?,
                    editor,
                })?,
            ));
        }
        if let Some(priority) = a.priority {
            let options: Vec<(&str, &str)> = Priority::ALL
                .iter()
                .map(|p| (p.label(), p.code()))
                .collect();
            items.push((
                "Priority",
                "priority".into(),
                self.choice(
                    words,
                    a,
                    "priority",
                    (priority.code(), priority.label()),
                    &options,
                    editable,
                )?,
            ));
        }
        if let Some(direction) = a.direction {
            let options: Vec<(&str, &str)> = Direction::ALL
                .iter()
                .map(|d| (d.label(), d.code()))
                .collect();
            items.push((
                "Direction",
                "direction".into(),
                self.choice(
                    words,
                    a,
                    "direction",
                    (direction.code(), direction.label()),
                    &options,
                    editable,
                )?,
            ));
        }
        match a.shape() {
            Shape::Call | Shape::Meeting => {
                items.push((
                    "Starts",
                    "starts_at".into(),
                    self.time(words, clock, a, "starts_at", a.starts_at, editable)?,
                ));
                items.push((
                    "Ends",
                    "ends_at".into(),
                    self.time(words, clock, a, "ends_at", a.ends_at, editable)?,
                ));
            }
            Shape::Task => {
                items.push((
                    "Due",
                    "due_at".into(),
                    self.time(words, clock, a, "due_at", a.due_at, editable)?,
                ));
                items.push((
                    "Start",
                    "start_at".into(),
                    self.time(words, clock, a, "start_at", a.start_at, editable)?,
                ));
            }
            Shape::Note => {}
        }
        if a.shape() == Shape::Meeting {
            for (title, key, value) in [
                ("Location", "location", a.location.clone()),
                ("Join link", "join_url", a.join_url.clone()),
                ("Meeting type", "meeting_type", a.meeting_type.clone()),
            ] {
                let mut field = self
                    .inline(words, a, key, value.unwrap_or_default(), editable)
                    .allow_empty();
                if key == "join_url" {
                    field = field.input_type("url");
                }
                items.push((title, key.replace('_', "-"), render(InlineEdit { field })?));
            }
        }
        if a.shape() == Shape::Call {
            items.push((
                "Outcome",
                "outcome".into(),
                render(InlineEdit {
                    field: self
                        .inline(
                            words,
                            a,
                            "outcome",
                            a.outcome.clone().unwrap_or_default(),
                            editable,
                        )
                        .allow_empty(),
                })?,
            ));
        }
        let hits = match &self.assignee_search {
            Some(query) if editable => {
                self.pages
                    .users
                    .search_staff(db, scope, crate::MANAGE, query)
                    .await?
            }
            _ => Vec::new(),
        };
        items.push((
            "Assigned to",
            "assignee".into(),
            render(
                bilibi_user::StaffInlinePicker {
                    id: "activity-assignee",
                    label: words.field("assignee_user_id", "Assigned to"),
                    selected: Some(&bilibi_user::StaffChoice {
                        id: a.assignee_user_id,
                        name: name(a.assignee_user_id),
                    }),
                    editable,
                    editing: self.assignee_search.is_some(),
                    query: self.assignee_search.as_deref().unwrap_or_default(),
                    hits: &hits,
                    open_event: "open_assignee",
                    search_event: "search_assignee",
                    pick_event: "save_field",
                    clear_event: "",
                    cancel_event: "cancel_assignee",
                    status: self.statuses.get("assignee"),
                }
                .inline(),
            )?,
        ));
        // Sharing needs a related record whose readers it is shared with.
        let (visibility, visibility_label) = if a.shared {
            ("shared", SHARED)
        } else {
            ("private", PRIVATE)
        };
        items.push((
            "Who can see it",
            "shared".into(),
            self.choice(
                words,
                a,
                "shared",
                (visibility, visibility_label),
                &[(PRIVATE, "private"), (SHARED, "shared")],
                editable && a.related.is_some(),
            )?,
        ));
        if a.shape() != Shape::Note {
            let own = a.reminder_minutes.as_deref();
            let offered = reminder_choices::options(own, "Default");
            let offered: Vec<(&str, &str)> = offered
                .iter()
                .map(|(label, code)| (label.as_str(), code.as_str()))
                .collect();
            items.push((
                "Reminders",
                "reminders".into(),
                self.choice(
                    words,
                    a,
                    "reminders",
                    (&reminder_choices::code(own), &reminder_choices::label(own)),
                    &offered,
                    editable,
                )?,
            ));
            items.push((
                "Email reminders",
                "reminder-email".into(),
                self.choice(
                    words,
                    a,
                    "reminder_email",
                    (
                        reminder_choices::email_code(a.reminder_email),
                        reminder_choices::email_label(a.reminder_email),
                    ),
                    reminder_choices::EMAIL,
                    editable,
                )?,
            ));
        }
        if let (Some(series), Some(index)) = (series, a.series_index) {
            let mut repeats = Html::text(&format!(
                "{}. This is occurrence {index}; {} in the series now. ",
                series.describe(),
                match series.live {
                    1 => "1 remains".to_owned(),
                    n => format!("{n} remain"),
                }
            ));
            repeats.push(&render(ActionLink {
                id: "activity-series-all",
                title: "See every occurrence of this series",
                href: &format!("/activities?display=list&series={}&state=all", series.id),
                body: Html::text("See all"),
                ..ActionLink::default()
            })?);
            items.push(("Repeats", "repeats".into(), repeats));
        }
        if let (Some(reminded), false) = (a.reminded_at, a.is_closed()) {
            items.push((
                "Reminded",
                "reminded".into(),
                clock.time("activity-reminded-at", reminded)?,
            ));
        }
        if !a.tags.is_empty() {
            // The labels of the codes it holds, each marked when retired.
            let client = db.get().await?;
            let mut listed = Html::EMPTY;
            for code in &a.tags {
                let label = self
                    .pages
                    .picklists
                    .label(&**client, scope, crate::TAGS, code)
                    .await?
                    .map_or_else(
                        || code.clone(),
                        |label| {
                            if label.retired {
                                format!("{} (retired)", label.text)
                            } else {
                                label.text
                            }
                        },
                    );
                if !listed.is_empty() {
                    listed.push(&Html::text(", "));
                }
                listed.push(&Html::text(&label));
            }
            items.push(("Tags", "tags".into(), listed));
        }
        let mut created = Html::text(&format!("{} · ", name(a.created_by)));
        created.push(&clock.time("activity-created-at", a.created_at)?);
        items.push(("Created by", "created-by".into(), created));
        if let Some(closed) = a.closed_at {
            items.push((
                "Closed",
                "closed".into(),
                clock.time("activity-closed-at", closed)?,
            ));
        }
        let ids: Vec<String> = items
            .iter()
            .map(|(_, key, _)| format!("activity-fact-{key}"))
            .collect();
        let facts: Vec<Fact> = items
            .into_iter()
            .zip(&ids)
            .map(|((title, key, value), id)| Fact {
                title: words.field(
                    match key.as_str() {
                        "title" => "subject",
                        "outcome" => "call_outcome",
                        "assignee" => "assignee_user_id",
                        "created-by" => "created_by",
                        "closed" => "closed_at",
                        _ => key.as_str(),
                    },
                    title,
                ),
                id,
                value,
            })
            .collect();
        render(Facts {
            id: "activity-facts",
            items: facts,
        })
    }

    async fn related(
        &self,
        db: &mut Db,
        scope: &Scope,
        words: &bilibi_grid::RecordWords,
        a: &Activity,
        editable: bool,
    ) -> Result<Html> {
        let label = words.field("related_id", "Related to");
        let resolved: Option<Resolved> = match &a.related {
            Some(r) => self
                .pages
                .records
                .resolve(db, scope, std::slice::from_ref(r))
                .await?
                .into_iter()
                .next(),
            None => None,
        };
        let mut body = render(SectionHeading {
            id: "activity-related-heading",
            title: label,
            description: if a.related.is_none() {
                "This activity is not about a record."
            } else {
                ""
            },
            ..SectionHeading::default()
        })?;
        let errors = match self.statuses.get("related") {
            CommitStatus::Error(message) => vec![message],
            _ => Vec::new(),
        };
        if editable {
            let selected = resolved.as_ref().map(|r| {
                (
                    format!("{}:{}", r.reference.kind, r.id),
                    r.pill("activity-related-pill", self.framed),
                )
            });
            let picker = render(RecordPicker::new(
                "activity-related",
                "related",
                "record",
                label,
                &self.query,
                &self.pages.records.picker_hits(&self.hits),
                selected
                    .as_ref()
                    .map(|(value, pill)| (value.as_str(), pill.clone())),
                ("pick_related", "clear_related"),
                errors,
            ))?;
            body.push(&render(Form {
                id: "activity-related-form",
                event: "related_change",
                change: true,
                body: picker,
                ..Form::default()
            })?);
            body.push(&render(CommitOutcome::saved(
                "activity-related-status",
                self.statuses.get("related"),
            ))?);
        } else if let Some(resolved) = &resolved {
            body.push(&render(
                resolved.pill("activity-related-pill", self.framed),
            )?);
        }
        render(Card {
            id: "activity-related-card",
            class: "ui-before",
            role: "region",
            labelledby: "activity-related-heading",
            body,
            ..Card::default()
        })
    }

    /// The guests: who, their role, their answer, whether an invitation went
    /// out, and a warning on a guest with no email address the reader may
    /// use. Editors add a person or an address and remove anyone but the
    /// assignee; an account guest answers for themselves.
    async fn guests(
        &self,
        db: &mut Db,
        scope: &Scope,
        a: &Activity,
        (guests, availability): (&[GuestRow], Option<&crate::Availability>),
        (emails, creatable): (&HashMap<i64, String>, &std::collections::HashSet<i64>),
        clock: &Clock,
        editable: bool,
    ) -> Result<Html> {
        let users: Vec<i64> = guests.iter().filter_map(|g| g.user_id).collect();
        let names = self.pages.names(db, scope, &users).await?;
        let people: Vec<Reference> = guests
            .iter()
            .filter_map(|g| {
                g.person
                    .map(|p| Reference::new("person", p.get().to_string()))
            })
            .collect();
        let named = self.pages.records.resolve(db, scope, &people).await?;
        let mut named = named.iter();
        let options: Vec<(&str, &str)> = Response::ALL
            .iter()
            .map(|r| (r.label(), r.code()))
            .collect();
        // On a single-day meeting the date is already in Details. Keep
        // dates when crossing midnight or waiting for the browser's zone.
        let same_day = clock.ready
            && a.starts_at.zip(a.ends_at).is_some_and(|(start, end)| {
                start.to_zoned(clock.tz()).date() == end.to_zoned(clock.tz()).date()
            });
        let overlap_time = |at| {
            if !same_day {
                return clock.time("", at);
            }
            let r = clock.display.render(
                at,
                bilibi_datetime::Format::Time,
                bilibi_datetime::Precision::Minute,
            );
            let mut i = bilibi_ui::flex_table::Instant::new(
                &r.iso,
                &r.text,
                &r.company,
                &r.utc,
                r.mode.as_str(),
            );
            i.format = "time";
            render(super::Time { id: "", i })
        };
        let mut items: Vec<(String, &str, Html)> = Vec::new();
        for guest in guests {
            let mut who = match (guest.user_id, guest.person, &guest.email) {
                (Some(user), _, _) => Html::text(&names.get(&user).cloned().unwrap_or_default()),
                (_, Some(_), _) => match named.next() {
                    Some(r) => {
                        render(r.pill(format!("activity-guest-{}-pill", guest.id), self.framed))?
                    }
                    None => Html::text("—"),
                },
                (_, _, Some(email)) => Html::text(email),
                _ => Html::text("—"),
            };
            let key = format!("response-{}", guest.id);
            let own = guest.user_id == Some(scope.user());
            let response = Response::parse(&guest.response).unwrap_or(Response::NoResponse);
            let badge = match response {
                Response::Accepted => BadgeKind::Success,
                Response::Declined => BadgeKind::Danger,
                Response::Tentative => BadgeKind::Warning,
                Response::NoResponse => BadgeKind::Neutral,
            };
            // An account guest answers for themselves; editors for anyone.
            // A plain select in its own change form: an inline choice's
            // trigger would cover the Remove button beside it.
            let answer = if a.shape().timed() && (editable || own) {
                let mut fields = render(
                    Field::in_form("answer", "guest")
                        .id(format!("activity-guest-{}-answer-guest", guest.id))
                        .kind(InputKind::Hidden)
                        .value(guest.id.to_string()),
                )?;
                fields.push(&render(
                    Field::in_form("answer", "response")
                        .id(format!("activity-guest-{}-answer", guest.id))
                        .label("Answer")
                        .kind(InputKind::Select)
                        .value(response.code())
                        .options(choices(&options))
                        .errors(match self.statuses.get(&key) {
                            CommitStatus::Error(message) => vec![message],
                            _ => Vec::new(),
                        }),
                )?);
                let mut answer = render(Form {
                    id: &format!("activity-guest-{}-answer-form", guest.id),
                    event: "respond",
                    change: true,
                    class: "mt-2",
                    body: fields,
                    ..Form::default()
                })?;
                answer.push(&render(CommitOutcome::saved(
                    format!("activity-guest-{}-answer-status", guest.id),
                    self.statuses.get(&key),
                ))?);
                answer
            } else if a.shape().timed() {
                render(Badge::status(badge, response.label()))?
            } else {
                Html::EMPTY
            };
            if let Some(answer) = guest
                .user_id
                .and_then(|user| availability?.accounts.get(&user))
            {
                who.push(&Html::text(" "));
                match answer {
                    None => who.push(&render(Badge::status(BadgeKind::Success, "Free"))?),
                    Some(slot) => {
                        who.push(&render(Badge::status(BadgeKind::Warning, "Busy"))?);
                        if let Some(title) = &slot.title {
                            who.push(&Html::text(&format!(" {title}")));
                        }
                        // The record already shows the whole interval. Only
                        // repeat the boundaries that differ from it.
                        let later = Some(slot.starts_at) != a.starts_at;
                        let earlier = Some(slot.ends_at) != a.ends_at;
                        if later {
                            who.push(&Html::text(" from "));
                            who.push(&overlap_time(slot.starts_at)?);
                        }
                        if earlier {
                            who.push(&Html::text(if later { " to " } else { " until " }));
                            who.push(&overlap_time(slot.ends_at)?);
                        }
                        if slot.more {
                            who.push(&Html::text(" · More overlaps"));
                        }
                    }
                }
            }
            if a.shape().timed() && guest.user_id.is_none() && !emails.contains_key(&guest.id) {
                who.push(&Html::text(" "));
                who.push(&render(Badge::status(
                    BadgeKind::Warning,
                    "No email address",
                ))?);
            }
            if let Some(at) = guest.invited_at {
                let sent = if guest.user_id.is_some() {
                    "told in the bell"
                } else if !emails.contains_key(&guest.id) {
                    "not emailed"
                } else if guest.invite_sent_at.is_some_and(|sent| sent >= at) {
                    "email sent"
                } else {
                    "email pending"
                };
                who.push(&Html::text(" Invited "));
                who.push(&clock.time(&format!("activity-guest-{}-invited", guest.id), at)?);
                who.push(&Html::text(&format!(" · {sent}")));
            }
            if editable && guest.role != "assignee" {
                who.push(&Html::text(" "));
                let id = guest.id.to_string();
                who.push(&render(Button {
                    id: &format!("activity-guest-{}-remove", guest.id),
                    button_type: "button",
                    event: "remove_guest",
                    name: "guest",
                    value: &id,
                    working: "Removing…",
                    body: Html::text("Remove"),
                    ..Button::default()
                })?);
            }
            if creatable.contains(&guest.id) {
                who.push(&Html::text(" "));
                let id = guest.id.to_string();
                who.push(&render(Button {
                    id: &format!("activity-guest-{}-create-person", guest.id),
                    button_type: "button",
                    event: "request_person",
                    name: "guest",
                    value: &id,
                    body: Html::text("Create person"),
                    ..Button::default()
                })?);
            }
            who.push(&answer);
            let role = match guest.role.as_str() {
                "creator" => "Creator",
                "assignee" => "Assignee",
                "related" => "Related",
                _ if guest.invited_at.is_some() => "Invited",
                _ => "Guest",
            };
            items.push((format!("activity-guest-{}", guest.id), role, who));
        }
        let facts: Vec<Fact> = items
            .iter()
            .map(|(id, role, who)| Fact {
                title: role,
                id,
                value: who.clone(),
            })
            .collect();
        let mut body = render(SectionHeading {
            id: "activity-guests-heading",
            title: "Guests",
            ..SectionHeading::default()
        })?;
        body.push(&render(Facts {
            id: "activity-guest-facts",
            items: facts,
        })?);
        if editable && a.shape().timed() && !a.is_closed() {
            let mut fields = render(RecordPicker::new(
                "activity-guest",
                "guest",
                "person",
                "Add a person",
                &self.guest_query,
                &self.pages.records.picker_hits(&self.guest_hits),
                None,
                ("pick_guest", "clear_guest"),
                Vec::new(),
            ))?;
            fields.push(&render(
                Field::in_form("guest", "email")
                    .id("activity-guest-email")
                    .label("Or an email address")
                    .kind(InputKind::Email)
                    .value(&self.guest_email)
                    .attr("maxlength", "254")
                    .attr("data-debounce", "300"),
            )?);
            let add = render(Button {
                id: "activity-guest-add",
                button_type: "submit",
                working: "Adding…",
                body: Html::text("Add guest"),
                ..Button::default()
            })?;
            body.push(
                &Form {
                    id: "activity-guest-form",
                    event: "guest_change",
                    change: true,
                    class: "ui-before",
                    body: fields,
                    actions: add,
                }
                .submit_event("add_guest_email")
                .map_err(|_| Error::Internal)?,
            );
        }
        render(Card {
            id: "activity-guests",
            class: "ui-before",
            role: "region",
            labelledby: "activity-guests-heading",
            body,
            ..Card::default()
        })
    }

    /// One answer for the summary and every guest. A declined guest is
    /// out of the group unless they still own the activity.
    async fn availability(
        &self,
        db: &Db,
        scope: &Scope,
        a: &Activity,
        guests: &[GuestRow],
    ) -> Result<Option<crate::Availability>> {
        if !a.shape().timed() || a.is_closed() {
            return Ok(None);
        }
        let (Some(start), Some(end)) = (a.starts_at, a.ends_at) else {
            return Err(Error::Invalid);
        };
        let mut users: Vec<_> = guests
            .iter()
            .filter(|g| g.response != Response::Declined.code())
            .filter_map(|g| g.user_id)
            .collect();
        users.push(a.assignee_user_id);
        let client = db.get().await?;
        self.pages
            .activities
            .availability_on(&**client, scope, start, end, &users, Some(a.id))
            .await
            .map(Some)
    }

    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        let client = db.get().await?;
        let words = bilibi_grid::RecordWords::load(&**client, scope, "activities").await?;
        db.release();

        let clock = Clock::new(db, &self.pages, scope, self.zone.zone.as_deref()).await?;
        let mut a = self.pages.activities.get(db, scope, self.id).await?;
        // Its tags, one more read on this page's connection: `get` takes a
        // proof client, which cannot read a list of rows.
        {
            let connection = db.get().await?;
            a.tags = crate::store::tags(&**connection, scope.tenant(), &[a.id])
                .await?
                .remove(&a.id)
                .unwrap_or_default();
        }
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
        let guests = self.pages.activities.guests(db, scope, self.id).await?;
        let check = self.availability(db, scope, &a, &guests).await;
        let mut notice = Html::EMPTY;
        match &check {
            Ok(Some(availability)) => {
                let busy = availability.accounts.values().flatten().count();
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
                    if let Some(at) = availability.next_start {
                        notice.push(&Html::text(" · Next opening "));
                        notice.push(&clock.time("activity-next-opening", at)?);
                    }
                }
            }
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
            Ok(None) => {}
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
        body.push(
            &self
                .guests(
                    db,
                    scope,
                    &a,
                    (&guests, check.as_ref().ok().and_then(Option::as_ref)),
                    (&emails, &creatable),
                    &clock,
                    editable,
                )
                .await?,
        );
        if let Some(confirm) = self.confirm {
            let (consequence, detail, verb, working, event) = match confirm {
                Confirm::Delete => (
                    format!("“{}” will be deleted.", a.title),
                    "It disappears from every list and record page.",
                    "Delete",
                    "Deleting…",
                    "delete",
                ),
                Confirm::SendInvites => (
                    format!("Every guest but you will be invited to “{}”.", a.title),
                    "Colleagues get a bell alert, and external guests get an email without internal notes.",
                    "Send invites",
                    "Sending…",
                    "send_invites",
                ),
            };
            let dialog = ConfirmDialog {
                id: "activity-confirm",
                consequence: &consequence,
                detail,
                confirm: verb,
                working,
                confirm_event: event,
                cancel_event: "cancel_confirm",
            };
            body.push(&if matches!(confirm, Confirm::Delete) {
                render(dialog.destructive())?
            } else {
                render(dialog)?
            });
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

/// Change series: which occurrences, and the values to give them.
fn series_dialog(a: &Activity, form: &SeriesForm) -> Result<Html> {
    let field = |key: &str, title: &str| {
        Field::in_form("series", key)
            .id(format!("activity-series-{}", key.replace('_', "-")))
            .label(title)
            .value(form.value(key))
    };
    let mut fields = vec![
        field("apply", "Change")
            .kind(InputKind::Select)
            .options(choices(&[
                ("This occurrence and the later ones", "following"),
                ("Every occurrence", "all"),
            ])),
        field("title", "Subject")
            .required()
            .attr("maxlength", "160"),
    ];
    match a.shape() {
        Shape::Call | Shape::Meeting => {
            fields.push(
                field("starts_at", "Starts")
                    .kind(InputKind::DatetimeLocal)
                    .hint(form.clock.hint()),
            );
            fields.push(field("ends_at", "Ends").kind(InputKind::DatetimeLocal));
        }
        Shape::Task => fields.push(
            field("due_at", "Due")
                .kind(InputKind::DatetimeLocal)
                .hint(form.clock.hint()),
        ),
        Shape::Note => {}
    }
    if a.shape() == Shape::Meeting {
        fields.push(field("location", "Location").attr("maxlength", "255"));
    }
    fields.push(
        field("description", "Description")
            .kind(InputKind::Textarea)
            .attr("rows", "3"),
    );
    let mut body = dialog_errors("activity-series-errors", &form.errors)?;
    for field in fields {
        body.push(&render(field)?);
    }
    let mut actions = render(Button {
        id: "activity-series-cancel",
        button_type: "button",
        event: "cancel_series",
        body: Html::text("Cancel"),
        ..Button::default()
    })?;
    actions.push(&render(Button {
        id: "activity-series-save",
        button_type: "submit",
        variant: ButtonVariant::Primary,
        working: "Saving…",
        body: Html::text("Change series"),
        ..Button::default()
    })?);
    let form = render(Form {
        id: "activity-series-form",
        event: "update_series",
        change: false,
        body,
        actions,
        ..Form::default()
    })?;
    render(Modal {
        id: "activity-series-dialog",
        title: "Change the series",
        cancel_event: "cancel_series",
        width: ModalWidth::Wide,
        description:
            "New times shift open occurrences only, while status changes one occurrence at a time.",
        body: form,
        ..Modal::default()
    })
}
