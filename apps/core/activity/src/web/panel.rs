//! The Activities panel on a record page: the Core company and person
//! pages, and any record page that renders the generic `record.activities`
//! embed for its own kind. Tasks and Calls, meetings and notes tabs, Log call,
//! New meeting, New task and New note with the record filled in, and Mark done
//! with a confirmation.
use super::{
    event, form::Dialog, icon, refusal, render, sentences, status_badge, BrowserZone, Clock, Pages,
    Refusal, Region, DONE_FAILED, DONE_FORBIDDEN,
};
use crate::{Activity, Filter, Reference, Shape, State};
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    lists::RecordLink, page::*, params, ActionLink, BuiltinColumn, Button, ButtonVariant, Card,
    ConfirmDialog, FlexRow, FlexTable, Html, Icon, IconButton, ListColumns, NoticeKind,
    PanelNotice, SectionHeading, Tab, TableEmpty, Tabs,
};
use serde_json::{json, Value};
use std::collections::HashMap;

bilibi_table_columns::table_columns! { "core/activity",
    static ACTIVITIES = bilibi_table_columns::TableColumns::new("core_activities")
        .shown(&[
            ("subject", "title"),
            ("assignee_user_id", "assignee"),
        ])
        .exclude(&[
            ("related_id", "Every row is of the record this panel is on"),
            ("related_kind", "Every row is of the record this panel is on"),
        ]);
}

/// Rows per tab; View all opens the list filtered to the record.
const ROWS: i64 = 10;

/// Which slice of a record's activities the panel shows.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum PanelTab {
    /// Events carrying the locked `task` tag.
    #[default]
    Tasks,
    /// Every other event on the record (calls, meetings, notes, ...).
    Other,
}

pub(crate) struct Panel {
    pages: Pages,
    record: Reference,
    anchor: String,
    framed: bool,
    tab: PanelTab,
    columns: ListColumns,
    zone: BrowserZone,
    dialog: Option<Dialog>,
    /// The activity Close asks about: its id, title and version.
    confirm: Option<(i64, String, i64)>,
    notice: Option<(NoticeKind, String)>,
}

/// The record the panel is about, from the path its host page passes.
fn record(operation: &str, path: &HashMap<String, String>) -> Result<Reference> {
    let id = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| path.get(*key))
            .filter(|id| id.parse::<i64>().is_ok_and(|id| id > 0))
            .cloned()
            .ok_or(Error::Invalid)
    };
    Ok(match operation {
        "company" => Reference::new("company", id(&["company_id", "id"])?),
        "person" => Reference::new("person", id(&["person_id", "id"])?),
        _ => {
            let kind = path.get("kind").ok_or(Error::Invalid)?;
            let id = path.get("id").ok_or(Error::Invalid)?;
            if kind.is_empty() || kind.len() > 100 || id.is_empty() || id.len() > 64 {
                return Err(Error::Invalid);
            }
            Reference::new(kind.as_str(), id.as_str())
        }
    })
}

impl Panel {
    pub fn new(pages: Pages, request: &PageRequest<'_, Scope>) -> Result<Self> {
        let anchor = request.path.get("panel").ok_or(Error::Invalid)?;
        if anchor.is_empty()
            || !anchor
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(Error::Invalid);
        }
        Ok(Self {
            pages,
            record: record(request.operation, request.path)?,
            anchor: anchor.clone(),
            framed: request.framed,
            tab: PanelTab::Tasks,
            // columns: ACTIVITIES
            columns: ListColumns::mount(
                &format!("{anchor}-activities"),
                vec![
                    BuiltinColumn::new("title", "Subject").grid_field("activities.subject"),
                    BuiltinColumn::new("kind", "Shape").grid_field("activities.kind"),
                    BuiltinColumn::new("status", "Status").grid_field("activities.status"),
                    BuiltinColumn::new("when", "When"),
                    BuiltinColumn::new("assignee", "Assigned to")
                        .grid_field("activities.assignee_user_id"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            zone: BrowserZone::new(),
            dialog: None,
            confirm: None,
            notice: None,
        })
    }

    async fn handle(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let name = event(value)?;
        if let Some(dialog) = &mut self.dialog {
            if dialog
                .event(db, &self.pages, scope, credential, name, value)
                .await?
            {
                return Ok(());
            }
        }
        match name {
            "browser_timezone" => self.zone.accept(value),
            "tab" => {
                self.tab = match value["tab"].as_str() {
                    Some("other") => PanelTab::Other,
                    _ => PanelTab::Tasks,
                };
            }
            "grid" => {
                let values = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.columns.handle(&values);
            }
            "new" => {
                if !self.pages.activities.may_create(db, scope).await? {
                    self.notice =
                        Some((NoticeKind::Error, bilibi_ui::forbidden("create activities")));
                    return Ok(());
                }
                if !super::has_filing_company(scope) {
                    self.notice = Some((NoticeKind::Error, super::NO_DESK.into()));
                    return Ok(());
                }
                let kind = match value["kind"].as_str() {
                    Some("call") => Shape::Call,
                    Some("meeting") => Shape::Meeting,
                    Some("note") => Shape::Note,
                    _ => Shape::Task,
                };
                let related = self
                    .pages
                    .records
                    .resolve(db, scope, std::slice::from_ref(&self.record))
                    .await?
                    .into_iter()
                    .next();
                let clock = Clock::new(db, &self.pages, scope, self.zone.zone.as_deref()).await?;
                self.dialog = Some(Dialog::new(kind, related, &clock).on_record());
            }
            "close_modal" => self.dialog = None,
            "save_event" => {
                let pages = self.pages.shared();
                let Some(dialog) = &mut self.dialog else {
                    return Ok(());
                };
                if dialog.submit_event() != name {
                    return Err(Error::Invalid);
                }
                if dialog
                    .submit(db, &pages, scope, credential, value)
                    .await?
                    .is_some()
                {
                    self.notice = Some((NoticeKind::Success, dialog.created_message()));
                    // Show the tab the new activity belongs on: tasks carry
                    // the `task` tag, every other shape sits in Calls, meetings and notes.
                    self.tab = if dialog.shape() == Shape::Task {
                        PanelTab::Tasks
                    } else {
                        PanelTab::Other
                    };
                    self.dialog = None;
                }
            }
            "request_close" => {
                let id = value["id"]
                    .as_str()
                    .and_then(|v| v.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                let activity = self.pages.activities.get(db, scope, id).await?;
                self.confirm = Some((activity.id, activity.title, activity.version));
            }
            "cancel_close" => self.confirm = None,
            "close" => {
                let Some((id, title, version)) = self.confirm.take() else {
                    return Ok(());
                };
                let call = self
                    .pages
                    .call(scope, credential, "close", "core.activity.close");
                self.notice = Some(
                    match self
                        .pages
                        .contracts
                        .submit(db, &call, json!({"id": id, "version": version}))
                        .await
                    {
                        Ok(_) => (NoticeKind::Success, format!("“{title}” marked done.")),
                        Err(error) => match refusal(error, DONE_FORBIDDEN, DONE_FAILED)? {
                            Refusal::Message(message) => (NoticeKind::Error, message),
                            Refusal::Fields(fields) => (NoticeKind::Error, sentences(&fields)),
                        },
                    },
                );
            }
            "clear_notice" | "clear-flash" => self.notice = None,
            "activity_change" | "tag_search" | "tag_pick" | "tag_remove" => {}
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    async fn row(
        &self,
        db: &Db,
        scope: &Scope,
        clock: &Clock,
        activity: &Activity,
        names: &HashMap<i64, String>,
        soon: jiff::SignedDuration,
    ) -> Result<FlexRow> {
        let id = activity.id.to_string();
        let mut kind = render(Icon {
            name: icon(activity.shape()),
            class: "size-4",
        })?;
        kind.push(&Html::text(&format!(" {}", activity.shape().label())));
        let mut row = FlexRow::new(&id)
            .slot(
                "title",
                render(RecordLink {
                    workspace: self.framed,
                    kind: crate::MODULE,
                    record_id: &id,
                    href: &format!("/activities/{id}"),
                    class: "font-medium text-ink-strong hover:underline",
                    body: Html::text(&activity.title),
                })?,
            )
            .slot("kind", kind)
            .slot("status", status_badge(activity, soon)?)
            .slot(
                "assignee",
                Html::text(
                    names
                        .get(&activity.assignee_user_id)
                        .map_or("—", String::as_str),
                ),
            );
        // A task without a due date has no time: the day it was created is
        // not when it happens.
        row.cells.insert(
            "when".into(),
            if activity.shape() == Shape::Task && activity.due_at.is_none() {
                bilibi_ui::flex_table::Cell::text("No due date")
            } else {
                bilibi_ui::flex_table::Cell::instant(clock.instant(activity.when()))
            },
        );
        if !activity.is_closed()
            && activity.shape().closing().is_some()
            && self.pages.activities.may_edit(db, scope, activity).await?
        {
            row.actions.push(&render(IconButton {
                id: &format!("{}-close-{id}", self.anchor),
                aria_label: &format!("Mark done for {}", activity.title),
                event: "request_close",
                name: "id",
                value: &id,
                class: "ui-named-action",
                ..IconButton::new("check-circle", "Mark done")
            })?);
        }
        row.dom_id = Some(format!("{}-activity-{id}", self.anchor));
        Ok(row)
    }

    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        let client = db.get().await?;
        let words = bilibi_grid::RecordWords::load(&**client, scope, "activities").await?;

        let clock = Clock::new(db, &self.pages, scope, self.zone.zone.as_deref()).await?;
        let filter = match self.tab {
            PanelTab::Tasks => Filter {
                state: State::All,
                tag: Some(Shape::Task.tag()),
                descending: true,
                page_size: ROWS,
                ..Filter::default()
            },
            PanelTab::Other => Filter {
                state: State::All,
                exclude_tag: Some(Shape::Task.tag()),
                descending: true,
                page_size: ROWS,
                ..Filter::default()
            },
        };
        let page = self
            .pages
            .activities
            .for_record_filtered(db, scope, &self.record, filter)
            .await?;
        let users: Vec<i64> = page.entries.iter().map(|a| a.assignee_user_id).collect();
        let names = self.pages.names(db, scope, &users).await?;
        let soon = self.pages.activities.imminent_window(db, scope).await?;
        let mut rows = Vec::with_capacity(page.entries.len());
        for activity in &page.entries {
            rows.push(self.row(db, scope, &clock, activity, &names, soon).await?);
        }
        let anchor = self.anchor.clone();
        let may_create = self.pages.activities.may_create(db, scope).await?;
        let can_file = may_create && super::has_filing_company(scope);
        let mut actions = Html::EMPTY;
        if can_file {
            for (kind, label) in [
                ("call", "Log call"),
                ("meeting", "New meeting"),
                ("task", "New task"),
                ("note", "New note"),
            ] {
                actions.push(&render(Button {
                    id: &format!("{anchor}-new-{kind}"),
                    button_type: "button",
                    event: "new",
                    name: "kind",
                    value: kind,
                    variant: if kind == "task" {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::default()
                    },
                    body: Html::text(label),
                    ..Button::default()
                })?);
            }
        }
        let heading_id = format!("{anchor}-heading");
        let mut content = render(SectionHeading {
            id: &heading_id,
            title: "Activities",
            actions,
            ..SectionHeading::default()
        })?;
        if may_create && !can_file {
            let notice = format!("{anchor}-no-desk");
            content.push(&super::no_desk_alert(db, scope, &notice).await?);
        }
        if let Some((kind, message)) = &self.notice {
            content.push(&render(PanelNotice {
                id: &format!("{anchor}-notice"),
                kind: *kind,
                dismiss_event: "clear_notice",
                class: "mb-2",
                body: Html::text(message),
            })?);
        }
        let (tasks_tab, other_tab) = (format!("{anchor}-tab-tasks"), format!("{anchor}-tab-other"));
        content.push(&render(Tabs {
            id: &format!("{anchor}-tabs"),
            label: "Activities",
            tabs: vec![
                Tab {
                    id: &tasks_tab,
                    ..Tab::button("tab", "tasks", "Tasks", self.tab == PanelTab::Tasks)
                },
                Tab {
                    id: &other_tab,
                    ..Tab::button(
                        "tab",
                        "other",
                        "Calls, meetings and notes",
                        self.tab == PanelTab::Other,
                    )
                },
            ],
            ..Tabs::default()
        })?);
        ACTIVITIES
            .load(
                db,
                scope,
                &mut self.columns,
                page.entries.iter().map(|activity| activity.id),
            )
            .await?;
        let mut table = FlexTable::new(&anchor, self.columns.flex_columns(), rows);
        table.event = "grid";
        self.columns.apply_to(&mut table);
        table.caption = match self.tab {
            PanelTab::Tasks => "Tasks",
            PanelTab::Other => "Calls, meetings and notes",
        };
        table.framed = false;
        table.actions = true;
        table.empty = Some(TableEmpty::Content(Html::text(match self.tab {
            PanelTab::Tasks => "No tasks yet.",
            PanelTab::Other => "No calls, meetings or notes yet.",
        })));
        content.push(&render(table)?);
        if page.total > ROWS {
            let href = match self.tab {
                PanelTab::Tasks => format!(
                    "/activities?display=list&related={}:{}&state=all&kind=task",
                    self.record.kind, self.record.id
                ),
                PanelTab::Other => format!(
                    "/activities?display=list&related={}:{}&state=all&exclude_tag=task",
                    self.record.kind, self.record.id
                ),
            };
            content.push(&render(ActionLink {
                id: &format!("{anchor}-all"),
                href: &href,
                body: Html::text(&format!("View all {}", page.total)),
                ..ActionLink::default()
            })?);
        }
        if let Some((_, title, _)) = &self.confirm {
            content.push(&render(ConfirmDialog {
                id: &format!("{anchor}-confirm"),
                consequence: &format!("“{title}” will be marked done."),
                detail: "A call or meeting is marked held, a task completed.",
                confirm: "Mark done",
                working: "Marking done…",
                confirm_event: "close",
                cancel_event: "cancel_close",
            })?);
        }
        if let Some(dialog) = &self.dialog {
            content.push(&dialog.render(
                &self.pages,
                scope,
                &words,
                &format!("{anchor}-new"),
                "close_modal",
                self.framed,
            )?);
        }
        let card = render(Card {
            id: &format!("{anchor}-card"),
            role: "region",
            labelledby: &heading_id,
            body: content,
            ..Card::default()
        })?;
        Ok(LiveBody {
            html: render(Region {
                id: &anchor,
                target: true,
                timezone_request: self.zone.request(),
                body: card,
            })?
            .to_string(),
            ..LiveBody::default()
        })
    }
}

impl LiveState<Scope, Error> for Panel {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh | LiveInput::Params(_) => {}
                LiveInput::Event(value) => {
                    self.handle(request.db, request.scope, request.credential, value)
                        .await?;
                }
            }
            self.view(request.db, request.scope).await
        })
    }
}
