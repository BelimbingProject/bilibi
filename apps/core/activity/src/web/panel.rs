//! The Activities panel on a record page: the Core company and person
//! pages, and any record page that renders the generic `record.activities`
//! embed for its own kind. One unified Activities table with a Kind filter,
//! Log call, New meeting, New task and New note with the record filled in,
//! and immediate Mark done with Reopen.
use super::{
    close_activity, company, event, form::Dialog, icon, render, reopen_activity, status_badge,
    BrowserZone, Clock, Pages, Region,
};
use crate::{Activity, Filter, Reference, Shape, State};
use bilibi_database::{Db, Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    choices, list_state::FILTERS_FORM, lists::RecordLink, page::*, params, ActionLink,
    BuiltinColumn, Card, FilterToolbar, FlexRow, FlexTable, Html, Icon, IconButton, ListColumns,
    NoticeKind, SectionHeading, TableEmpty, ToolbarControl,
};
use serde_json::Value;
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

/// Rows shown in the panel; View all opens the list filtered to the record.
const ROWS: i64 = 10;

pub(crate) struct Panel {
    pages: Pages,
    record: Reference,
    anchor: String,
    framed: bool,
    kind: Option<Shape>,
    just_created: Option<i64>,
    columns: KeptColumns,
    zone: BrowserZone,
    dialog: Option<Dialog>,
    notice: Option<(NoticeKind, String, Option<i64>)>,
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
    pub async fn new(
        db: &Db,
        pages: Pages,
        scope: &Scope,
        request: &PageRequest<'_, Scope>,
    ) -> Result<Self> {
        let anchor = request.path.get("panel").ok_or(Error::Invalid)?;
        if anchor.is_empty()
            || !anchor
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(Error::Invalid);
        }
        // columns: ACTIVITIES
        let columns = ListColumns::mount(
            &format!("{anchor}-activities"),
            vec![
                BuiltinColumn::new("title", "Subject").grid_field("activities.subject"),
                BuiltinColumn::new("kind", "Kind").grid_field("activities.kind"),
                BuiltinColumn::new("status", "Status").grid_field("activities.status"),
                BuiltinColumn::new("when", "When"),
                BuiltinColumn::new("assignee", "Assigned to")
                    .grid_field("activities.assignee_user_id"),
            ],
        )
        .map_err(|_| Error::Internal)?;
        let columns = KeptColumns::open(
            pages.views.clone(),
            db,
            scope,
            "core-activity-panel",
            columns,
            &HashMap::new(),
        )
        .await?;
        Ok(Self {
            pages,
            record: record(request.operation, request.path)?,
            anchor: anchor.clone(),
            framed: request.framed,
            kind: None,
            just_created: None,
            columns,
            zone: BrowserZone::new(),
            dialog: None,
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
            return Ok(());
        }
        match name {
            "browser_timezone" => self.zone.accept(value),
            "filters" => {
                let filters = params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.just_created = None;
                self.kind = filters.get("kind").and_then(|kind| Shape::parse(kind));
            }
            "grid" => {
                let values = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.columns.handle(db, scope, &values).await;
            }
            "new" => {
                if !self.pages.activities.may_create(db, scope).await? {
                    self.notice = Some((
                        NoticeKind::Error,
                        bilibi_ui::forbidden("create activities"),
                        None,
                    ));
                    return Ok(());
                }
                let companies = company::writable_companies(db, scope).await?;
                if companies.is_empty() {
                    self.notice = Some((NoticeKind::Error, super::NO_DESK.into(), None));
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
                self.dialog = Some(
                    Dialog::new(kind, related, &clock)
                        .on_record()
                        .with_companies(scope, companies),
                );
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
                if let Some(id) = dialog.submit(db, &pages, scope, credential, value).await? {
                    self.just_created = Some(id);
                    self.notice = Some((NoticeKind::Success, dialog.created_message(), None));
                    if self.kind.is_some_and(|kind| kind != dialog.shape()) {
                        self.kind = None;
                    }
                    self.dialog = None;
                }
            }
            "close" => {
                self.notice = Some(
                    match close_activity(db, &self.pages, scope, credential, value).await? {
                        Ok((id, msg)) => (NoticeKind::Success, msg, Some(id)),
                        Err(msg) => (NoticeKind::Error, msg, None),
                    },
                );
            }
            "reopen" => {
                self.notice = Some(
                    match reopen_activity(db, &self.pages, scope, credential, value).await? {
                        Ok(msg) => (NoticeKind::Success, msg, None),
                        Err(msg) => (NoticeKind::Error, msg, None),
                    },
                );
            }
            "clear_notice" | "clear-flash" => self.notice = None,
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    fn row(
        &self,
        editable: bool,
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
        row.cells.insert(
            "when".into(),
            if activity.shape() == Shape::Task && activity.due_at.is_none() {
                bilibi_ui::flex_table::Cell::text("No due date")
            } else {
                bilibi_ui::flex_table::Cell::instant(clock.instant(activity.when()))
            },
        );
        if editable && !activity.is_closed() && activity.shape().closing().is_some() {
            row.actions.push(&render(IconButton {
                id: &format!("{}-close-{id}", self.anchor),
                aria_label: &format!("Mark done for {}", activity.title),
                event: "close",
                data_role: "write",
                name: "id",
                value: &id,
                class: "ui-named-action",
                ..IconButton::new("check-circle", "Mark done")
            })?);
        } else if editable
            && activity.is_closed()
            && activity.shape().opening().is_some()
            && self.notice.as_ref().and_then(|n| n.2) != Some(activity.id)
        {
            row.actions.push(&render(IconButton {
                id: &format!("{}-reopen-{id}", self.anchor),
                aria_label: &format!("Reopen {}", activity.title),
                event: "reopen",
                data_role: "write",
                name: "id",
                value: &id,
                class: "ui-named-action",
                ..IconButton::new("arrow-uturn-left", "Reopen")
            })?);
        }
        row.dom_id = Some(format!("{}-activity-{id}", self.anchor));
        Ok(row)
    }

    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        let client = db.get().await?;
        let words = bilibi_grid::RecordWords::load(&**client, scope, "activities").await?;
        db.release();

        let clock = Clock::new(db, &self.pages, scope, self.zone.zone.as_deref()).await?;
        let filter = Filter {
            state: State::All,
            kind: self.kind,
            descending: true,
            page_size: ROWS,
            ..Filter::default()
        };
        let mut page = self
            .pages
            .activities
            .for_record_filtered(db, scope, &self.record, filter)
            .await?;
        if let Some(id) = self
            .just_created
            .filter(|id| !page.entries.iter().any(|a| a.id == *id))
        {
            match self.pages.activities.get(db, scope, id).await {
                Ok(activity)
                    if activity.related.as_ref() == Some(&self.record)
                        && self.kind.is_none_or(|kind| kind == activity.shape()) =>
                {
                    page.entries.insert(0, activity);
                    page.entries.truncate(ROWS as usize);
                }
                Ok(_) | Err(Error::Forbidden | Error::NotFound) => self.just_created = None,
                Err(error) => return Err(error),
            }
        }
        let users: Vec<i64> = page.entries.iter().map(|a| a.assignee_user_id).collect();
        let names = self.pages.names(db, scope, &users).await?;
        let soon = self.pages.activities.imminent_window(db, scope).await?;
        let editable =
            crate::store::editable_rows(&**db.get().await?, scope, &page.entries).await?;
        let mut rows = Vec::with_capacity(page.entries.len());
        for activity in &page.entries {
            rows.push(self.row(
                editable.contains(&activity.id),
                &clock,
                activity,
                &names,
                soon,
            )?);
        }
        let anchor = self.anchor.clone();
        let may_create = self.pages.activities.may_create(db, scope).await?;
        let can_file = company::may_file(db, scope, may_create).await?;
        let actions = if can_file {
            company::create_buttons(&anchor)?
        } else {
            Html::EMPTY
        };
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
        content.push(&super::activity_notice(
            &format!("{anchor}-notice"),
            &self.notice,
        )?);
        content.push(&render(FilterToolbar::new(
            &format!("{anchor}-filters"),
            vec![ToolbarControl::select(
                &format!("{anchor}-kind"),
                "kind",
                "Kind",
                self.kind.map_or("all", Shape::code),
                choices(&[
                    ("All kinds", "all"),
                    ("Calls", "call"),
                    ("Meetings", "meeting"),
                    ("Tasks", "task"),
                    ("Notes", "note"),
                ]),
            )
            .grid_field("activities.kind")],
        ))?);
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
        table.caption = "Activities";
        table.framed = false;
        table.actions = true;
        table.empty = Some(TableEmpty::Content(Html::text(match self.kind {
            Some(Shape::Call) => "No calls yet.",
            Some(Shape::Meeting) => "No meetings yet.",
            Some(Shape::Task) => "No tasks yet.",
            Some(Shape::Note) => "No notes yet.",
            None => "No activities yet.",
        })));
        content.push(&render(table)?);
        if page.total > ROWS {
            let mut href = format!(
                "/activities?display=list&related={}:{}&state=all",
                self.record.kind, self.record.id
            );
            if let Some(kind) = self.kind {
                href.push_str(&format!("&kind={}", kind.code()));
            }
            content.push(&render(ActionLink {
                id: &format!("{anchor}-all"),
                href: &href,
                body: Html::text(&format!("View all {}", page.total)),
                ..ActionLink::default()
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
