//! The record page's staff Access card and `+ Share` modal: who in the tenant
//! holds explicit access to this document, and a server-searched staff
//! `MultiSelect` modal that grants access through `core.document.share`.
use super::{customers, customers::Outcome, render, Clock, Pages, Refusal};
use crate::{AccessGrant, VIEW};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    error_sentence, params, Alert, Button, ButtonVariant, Card, Choice, CreateButton, ErrorSummary,
    Fact, Facts, Field, Form, Html, InputKind, Modal, MultiSelect, SectionHeading, StatusKind,
};
use jiff::tz::TimeZone;
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct StaffSharing {
    modal: Option<ShareDraft>,
}

struct ShareDraft {
    query: String,
    hits: Vec<bilibi_user::StaffChoice>,
    selected: Vec<(i64, String)>,
    until: String,
    download: bool,
    manage: bool,
    allow_share: bool,
    email: bool,
    notice: String,
    errors: BTreeMap<String, Vec<String>>,
}

impl Default for ShareDraft {
    fn default() -> Self {
        Self {
            query: String::new(),
            hits: Vec::new(),
            selected: Vec::new(),
            until: String::new(),
            download: true,
            manage: false,
            allow_share: false,
            email: false,
            notice: String::new(),
            errors: BTreeMap::new(),
        }
    }
}

impl ShareDraft {
    fn read_form(&mut self, value: &Value) -> Result<()> {
        let form = params::form_values_checked(value, "share", params::FIELD_LIMIT)
            .map_err(Error::refused)?;
        if let Some(until) = form.get("until") {
            self.until = until.trim().chars().take(10).collect();
        }
        let checked = |key: &str, current: bool| match form.get(key) {
            Some(v) => v == "true",
            None if !form.is_empty() => false,
            None => current,
        };
        self.download = checked("download", self.download);
        self.manage = checked("manage", self.manage);
        self.allow_share = checked("allow_share", self.allow_share);
        self.email = checked("email", self.email);
        Ok(())
    }
}

fn field_errors(errors: &BTreeMap<String, Vec<String>>, key: &str, label: &str) -> Vec<String> {
    errors
        .get(key)
        .into_iter()
        .flatten()
        .map(|msg| error_sentence(label, msg))
        .collect()
}

impl StaffSharing {
    async fn search(&mut self, db: &Db, pages: &Pages, scope: &Scope, query: String) -> Result<()> {
        let hits = match pages.users.search_staff(db, scope, VIEW, &query).await {
            Ok(hits) => hits,
            Err(Error::Forbidden) => Vec::new(),
            Err(error) => return Err(error),
        };
        if let Some(draft) = &mut self.modal {
            draft.query = query;
            draft.hits = hits;
        }
        Ok(())
    }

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
            "open_share" => {
                self.modal = Some(ShareDraft::default());
                self.search(db, pages, scope, String::new()).await?;
                Ok(Outcome::Handled(None))
            }
            "close_share" => {
                self.modal = None;
                Ok(Outcome::Handled(None))
            }
            "share_change" => {
                if let Some(draft) = &mut self.modal {
                    draft.read_form(value)?;
                }
                Ok(Outcome::Handled(None))
            }
            "share_staff_search" => {
                let query: String = value["query"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .chars()
                    .take(100)
                    .collect();
                if self.modal.is_some() {
                    self.search(db, pages, scope, query).await?;
                }
                Ok(Outcome::Handled(None))
            }
            "share_staff_pick" => {
                let id = value["value"]
                    .as_str()
                    .and_then(|v| v.parse::<i64>().ok())
                    .filter(|id| *id > 0)
                    .ok_or(Error::Invalid)?;
                if let Some(draft) = &mut self.modal {
                    if !draft.selected.iter().any(|(existing, _)| *existing == id) {
                        if !draft.hits.iter().any(|hit| hit.id == id) {
                            return Err(Error::Invalid);
                        }
                        let hits = pages
                            .users
                            .search_staff(db, scope, VIEW, &draft.query)
                            .await?;
                        let hit = hits.iter().find(|hit| hit.id == id).ok_or(Error::Invalid)?;
                        let label = staff_label(hit);
                        draft.selected.push((id, label));
                    }
                    draft.errors.remove("people");
                }
                Ok(Outcome::Handled(None))
            }
            "share_staff_remove" => {
                let id = value["value"]
                    .as_str()
                    .and_then(|v| v.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                if let Some(draft) = &mut self.modal {
                    draft.selected.retain(|(existing, _)| *existing != id);
                }
                Ok(Outcome::Handled(None))
            }
            "share" => {
                let Some(draft) = &mut self.modal else {
                    return Ok(Outcome::Handled(None));
                };
                draft.read_form(value)?;
                draft.errors.clear();
                if draft.selected.is_empty() {
                    draft
                        .errors
                        .insert("people".into(), vec!["choose at least one person".into()]);
                    return Ok(Outcome::Handled(None));
                }
                let recipients = draft.selected.clone();
                let mut granted = 0;
                let mut rate_limited = 0;
                let mut queued = 0;
                for (user_id, _) in recipients {
                    let mut input = json!({
                        "id": document,
                        "user_id": user_id,
                        "download": draft.download,
                        "manage": draft.manage,
                        "share": draft.allow_share,
                        "email": draft.email,
                    });
                    if !draft.until.is_empty() {
                        input["until"] = json!(draft.until);
                    }
                    match pages
                        .submit(
                            db,
                            scope,
                            credential,
                            "share",
                            "core.document.share",
                            input,
                            "Access was not changed. Try again.",
                        )
                        .await?
                    {
                        Ok(saved) => {
                            granted += 1;
                            draft.selected.retain(|(id, _)| *id != user_id);
                            match saved["result"]["email"].as_str() {
                                Some("rate_limited") => rate_limited += 1,
                                Some("queued") => queued += 1,
                                _ => {}
                            }
                        }
                        Err(Refusal::Fields(fields)) => {
                            for (field, msgs) in fields {
                                let target = if field == "until" { "until" } else { "people" };
                                draft.errors.entry(target.into()).or_default().extend(msgs);
                            }
                            break;
                        }
                        Err(Refusal::Message(msg)) => {
                            draft.errors.insert("people".into(), vec![msg]);
                            break;
                        }
                    }
                }
                if granted == 0 {
                    return Ok(Outcome::Handled(None));
                }
                let partial = !draft.selected.is_empty();
                let mut message = if partial {
                    format!(
                        "Access saved for {granted} of {} people.",
                        granted + draft.selected.len()
                    )
                } else {
                    "Access saved.".into()
                };
                if queued > 0 {
                    message.push_str(&format!(" {queued} queued for email delivery."));
                }
                if rate_limited > 0 {
                    message.push_str(&format!(" {rate_limited} could not be emailed because the sending limit was reached."));
                }
                if partial {
                    draft.notice = message.clone();
                } else {
                    self.modal = None;
                }
                let flash = (
                    if partial || rate_limited > 0 {
                        StatusKind::Warning
                    } else {
                        StatusKind::Success
                    },
                    message,
                );
                Ok(Outcome::Handled(Some(flash)))
            }
            _ => Ok(Outcome::NotMine),
        }
    }

    pub(super) async fn render(
        &self,
        db: &Db,
        pages: &Pages,
        scope: &Scope,
        clock: &Clock,
        zone: &TimeZone,
        grants: &[AccessGrant],
    ) -> Result<Html> {
        let users: Vec<i64> = grants.iter().map(|grant| grant.user_id).collect();
        let names = pages.names(db, scope, &users).await?;
        let mut body = render(SectionHeading {
            id: "document-sharing-heading",
            title: "Access",
            description: "Only the people listed here can find this document.",
            actions: render(CreateButton {
                noun: "Share",
                id: "document-share-open",
                event: "open_share",
                button_type: "button",
                ..CreateButton::default()
            })?,
            ..SectionHeading::default()
        })?;
        let mut ids = Vec::with_capacity(grants.len());
        let mut items = Vec::with_capacity(grants.len());
        for grant in grants {
            let title = names
                .get(&grant.user_id)
                .cloned()
                .unwrap_or_else(|| format!("Account {}", grant.user_id));
            let mut permissions = vec!["View"];
            if grant.can_download {
                permissions.push("Download");
            }
            if grant.can_manage {
                permissions.push("Manage");
            }
            if grant.can_share {
                permissions.push("Share");
            }
            let mut value = Html::text(&permissions.join(" · "));
            if let Some(end) = grant.expires_at {
                value.push(&customers::ends(clock, end, zone));
            }
            if grant.user_id != scope.user() {
                value.push(&render(Button {
                    id: &format!("document-access-{}-remove", grant.id),
                    button_type: "button",
                    event: "request_unshare",
                    name: "grant",
                    value: &grant.id.to_string(),
                    variant: ButtonVariant::Danger,
                    body: Html::text("Remove"),
                    ..Button::default()
                })?);
            }
            ids.push(format!("document-access-{}", grant.id));
            items.push((title, value));
        }
        body.push(&render(Facts {
            id: "document-access-list",
            items: items
                .iter()
                .zip(&ids)
                .map(|((title, value), id)| Fact {
                    title,
                    id,
                    value: value.clone(),
                })
                .collect(),
        })?);
        if let Some(draft) = &self.modal {
            body.push(&render_modal(draft)?);
        }
        render(Card {
            id: "document-sharing",
            class: "ui-before",
            role: "region",
            labelledby: "document-sharing-heading",
            body,
            ..Card::default()
        })
    }
}

fn staff_label(hit: &bilibi_user::StaffChoice) -> String {
    format!("{} (account #{})", hit.name, hit.id)
}

fn render_modal(draft: &ShareDraft) -> Result<Html> {
    let mut fields = Html::EMPTY;
    if !draft.notice.is_empty() {
        fields.push(&render(Alert {
            id: "document-share-result",
            kind: StatusKind::Warning,
            body: Html::text(&draft.notice),
            ..Alert::default()
        })?);
    }
    if !draft.errors.is_empty() {
        let mut summary = ErrorSummary::new("document-share-errors");
        for (key, messages) in &draft.errors {
            let (target, label) = if key == "until" {
                ("document-share-until", "Access until")
            } else {
                ("document-share-people", "People")
            };
            for msg in messages {
                summary.push(target, error_sentence(label, msg));
            }
        }
        fields.push(&render(summary)?);
    }
    let mut people = MultiSelect::new("document-share-people", "share[user_ids][]")
        .label("People")
        .server_search(
            "share_staff_search",
            "share_staff_pick",
            "share_staff_remove",
        )
        .query(&draft.query)
        .selected(
            draft
                .selected
                .iter()
                .map(|(id, name)| Choice::new(name, id.to_string()))
                .collect(),
        )
        .results(
            draft
                .hits
                .iter()
                .filter(|hit| !draft.selected.iter().any(|(id, _)| *id == hit.id))
                .map(|hit| Choice::new(staff_label(hit), hit.id.to_string()))
                .collect(),
        )
        .wrap_chips()
        .required();
    people.errors = field_errors(&draft.errors, "people", "People");
    fields.push(&render(people)?);
    fields.push(&render(
        Field::in_form("share", "until")
            .id("document-share-until")
            .label("Access until")
            .kind(InputKind::Date)
            .value(&draft.until)
            .hint("Last day of access in the filing company's time zone.")
            .errors(field_errors(&draft.errors, "until", "Access until")),
    )?);
    for (key, label, checked) in [
        ("download", "Allow downloads", draft.download),
        ("manage", "Allow changes", draft.manage),
        ("allow_share", "Allow sharing", draft.allow_share),
        ("email", "Email them a link", draft.email),
    ] {
        fields.push(&render(
            Field::in_form("share", key)
                .id(format!("document-share-{key}"))
                .label(label)
                .kind(InputKind::Checkbox)
                .checked(checked),
        )?);
    }
    let mut actions = render(Button {
        id: "document-share-cancel",
        button_type: "button",
        event: "close_share",
        body: Html::text("Cancel"),
        ..Button::default()
    })?;
    actions.push(&render(Button {
        id: "document-share-save",
        button_type: "submit",
        variant: ButtonVariant::Primary,
        working: "Saving…",
        body: Html::text("Save access"),
        ..Button::default()
    })?);
    let form = Form {
        id: "document-share-form",
        event: "share_change",
        change: true,
        body: fields,
        actions,
        ..Form::default()
    }
    .submit_event("share")
    .map_err(|_| Error::Internal)?;
    render(Modal {
        id: "document-share-modal",
        title: "Share document",
        cancel_event: "close_share",
        close_icon: true,
        body: form,
        ..Modal::default()
    })
}
