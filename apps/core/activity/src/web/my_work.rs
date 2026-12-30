//! My work combines the bell's module previews with the Calendar's dated activities.
//! Mark done uses the same contract as the Activities panel, with one-click Reopen.
use super::{close_activity, event, render, reopen_activity, BrowserZone, Clock, Pages, Region};
use crate::contributions::CALENDAR_ADDRESS;
use crate::Reference;
use askama::Template;
use bilibi_dashboard::{PanelArgs, PanelCache};
use bilibi_database::{Db, Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_notifications::TodoList;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    lists::RecordLink, page::*, params, ActionLink, Alert, BuiltinColumn, FlexColumn, FlexRow,
    FlexTable, Html, IconButton, ListColumns, LivePanelStack, NoticeKind, SectionHeading,
    StatusKind, TableEmpty,
};
use jiff::{tz::TimeZone, Timestamp, ToSpan};
use serde_json::Value;
use std::collections::HashMap;

bilibi_table_columns::table_columns! { "core/activity",
    static WORK = bilibi_table_columns::TableColumns::new("core_activities")
        .shown(&[
            ("subject", "activity"),
            ("related_id", "about"),
            ("related_kind", "about"),
        ]);
}

pub(crate) struct MyWork {
    pages: Pages,
    args: PanelArgs,
    cache: PanelCache,
    columns: KeptColumns,
    zone: BrowserZone,
    notice: Option<(NoticeKind, String, Option<i64>)>,
    framed: bool,
}

impl MyWork {
    pub fn new(pages: Pages, request: &PageRequest<'_, Scope>) -> Result<Self> {
        // columns: WORK
        let columns = KeptColumns::later(
            pages.views.clone(),
            "core-activity-my-work",
            ListColumns::mount(
                "my-work",
                vec![
                    BuiltinColumn::new("when", "When"),
                    BuiltinColumn::new("activity", "Activity"),
                    BuiltinColumn::new("about", "About"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            &Default::default(),
        );
        Ok(Self {
            pages,
            args: PanelArgs::from_request(request)?,
            cache: PanelCache::default(),
            columns,
            zone: BrowserZone::new(),
            notice: None,
            framed: request.framed,
        })
    }

    async fn handle(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        match event(value)? {
            "browser_timezone" => self.zone.accept(value),
            "grid" if bilibi_authz::holds(&**db.get().await?, scope, crate::VIEW).await? => {
                let values = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.columns.handle(db, scope, &values).await;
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

    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<Html> {
        let clock = Clock::new(db, &self.pages, scope, self.zone.zone.as_deref()).await?;
        let mut parts = Vec::new();
        let todos = self
            .pages
            .activities
            .notifications
            .todos(db, scope, Default::default())
            .await;
        let incomplete = match todos {
            Ok(read) => {
                // Calendar already shows activities with their own date window and actions.
                for list in read
                    .lists
                    .into_iter()
                    .filter(|list| list.key != crate::reminders::TODO_KEY)
                {
                    if let Some(group) = self.preview(list, &clock)? {
                        parts.push(group);
                    }
                }
                !read.skipped.is_empty()
            }
            Err(_) => true,
        };
        if incomplete {
            parts.push(render(Alert {
                id: "my-work-incomplete",
                kind: StatusKind::Warning,
                body: Html::text("Some lists are unavailable. Refresh to try again."),
                ..Alert::default()
            })?);
        }
        let has_other_parts = !parts.is_empty();
        let sees_activities = bilibi_authz::holds(&**db.get().await?, scope, crate::VIEW).await?;
        let mut body = render(SectionHeading {
            id: "my-work-heading",
            title: "My work",
            description: if sees_activities && !has_other_parts {
                "Activities overdue, today and the next 7 days."
            } else {
                ""
            },
            ..SectionHeading::default()
        })?;
        if sees_activities {
            parts.push(self.calendar(db, scope, &clock, has_other_parts).await?);
        } else if parts.is_empty() {
            parts.push(render(bilibi_ui::Card {
                id: "my-work-empty-card",
                body: render(
                    bilibi_ui::EmptyState::missing("No work waiting.", "").id("my-work-empty"),
                )?,
                ..bilibi_ui::Card::default()
            })?);
        }
        body.push(&render(LivePanelStack {
            parts: &parts,
            panel_ids: &[],
        })?);
        self.frame(body)
    }

    async fn calendar(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        clock: &Clock,
        show_heading: bool,
    ) -> Result<Html> {
        self.columns.ready(db, scope).await?;
        let until = window_end(Timestamp::now(), &clock.zone);
        let work = match self.pages.activities.my_work(db, scope, until).await {
            Ok(work) => work,
            Err(Error::Forbidden) => return Ok(forbidden()),
            Err(error) => return Err(error),
        };
        let references: Vec<Reference> = work
            .entries
            .iter()
            .filter_map(|activity| activity.related.clone())
            .collect();
        let resolved = self.pages.records.resolve(db, scope, &references).await?;
        let named: HashMap<(&str, &str), &bilibi_records::Resolved> = resolved
            .iter()
            .map(|item| {
                (
                    (item.reference.kind.as_str(), item.reference.id.as_str()),
                    item,
                )
            })
            .collect();
        let editable = if self.args.editing {
            Default::default()
        } else {
            crate::store::editable_rows(&**db.get().await?, scope, &work.entries).await?
        };
        let mut rows = Vec::with_capacity(work.entries.len());
        for activity in &work.entries {
            rows.push(self.row(editable.contains(&activity.id), clock, activity, &named)?);
        }
        let mut body = if show_heading {
            render(SectionHeading {
                id: "my-work-activities",
                title: "Activities",
                description: "Overdue, today and the next 7 days.",
                ..SectionHeading::default()
            })?
        } else {
            Html::EMPTY
        };
        body.push(&super::activity_notice("my-work", &self.notice)?);
        WORK.load(
            db,
            scope,
            &mut self.columns,
            work.entries.iter().map(|activity| activity.id),
        )
        .await?;
        if rows.is_empty() {
            body.push(&render(bilibi_ui::Card {
                id: "my-work-empty-card",
                body: render(self.empty())?,
                ..bilibi_ui::Card::default()
            })?);
        } else {
            let mut table = FlexTable::new("my-work", self.columns.flex_columns(), rows)
                .phone_columns(&["activity", "when", "about"]);
            self.columns.apply_to(&mut table);
            table.caption = "Activities";
            table.framed = false;
            table.actions = true;
            table.empty = Some(TableEmpty::Content(render(self.empty())?));
            body.push(&render(table)?);
        }
        if work.total > work.entries.len() as i64 && !self.args.editing {
            body.push(&render(ActionLink {
                id: "my-work-all",
                title: "View all on Calendar",
                href: "/activities?display=list&mine=todo",
                body: Html::text("View all on Calendar"),
                ..ActionLink::default()
            })?);
        }
        Ok(body)
    }

    fn preview(&self, list: TodoList, clock: &Clock) -> Result<Option<Html>> {
        let id = format!("my-work-{}", list.key.replace('.', "-"));
        let more = list.more || list.count > list.items.len();
        let see_all = list.see_all.filter(|_| more);
        if list.items.is_empty() && see_all.is_none() {
            return Ok(None);
        }
        let mut actions = Html::EMPTY;
        if let Some(url) = see_all.filter(|_| !self.args.editing) {
            let label = format!("See all {}", list.label);
            actions = render(ActionLink {
                id: &format!("{id}-all"),
                title: &label,
                href: &url,
                body: Html::text(&label),
                ..ActionLink::default()
            })?;
        }
        let title = if list.more && list.count > 0 {
            format!("{} {}+", list.label, list.count)
        } else {
            list.label.to_owned()
        };
        let mut group = render(SectionHeading {
            id: &format!("{id}-heading"),
            title: &title,
            count: (!list.more).then_some(list.count),
            actions,
            ..SectionHeading::default()
        })?;
        if !list.items.is_empty() {
            let mut columns = vec![FlexColumn::new("item", "item", "To do")
                .unsortable()
                .fixed()];
            if list.items.iter().any(|item| item.due_at.is_some()) {
                columns.push(FlexColumn::new("due", "due", "Due").unsortable().fixed());
            }
            let mut rows = Vec::new();
            for (index, item) in list.items.into_iter().enumerate() {
                let mut title = item.title;
                if let Some(amount) = item.amount {
                    let value = bilibi_locale::money_in_full(amount.value, amount.value.scale());
                    title.push_str(&format!(" · {value} {}", amount.currency));
                }
                let link = if self.args.editing {
                    Html::text(&title)
                } else {
                    render(TodoLink {
                        href: &item.url,
                        text: &title,
                        top: self.framed,
                    })?
                };
                let mut row = FlexRow::new(index.to_string()).slot("item", link);
                if let Some(due) = item.due_at {
                    row.cells
                        .insert("due".into(), bilibi_ui::Cell::instant(clock.instant(due)));
                }
                rows.push(row);
            }
            let mut table = FlexTable::new(&id, columns, rows).phone_columns(&["item", "due"]);
            table.event = "";
            table.framed = false;
            table.caption = list.label;
            group.push(&render(table)?);
        }
        Ok(Some(group))
    }

    fn empty(&self) -> bilibi_ui::EmptyState {
        let mut empty =
            bilibi_ui::EmptyState::missing("No activities due.", "").id("my-work-empty");
        if !self.args.editing {
            empty = empty.action(
                render(ActionLink {
                    id: "my-work-calendar",
                    title: "Open calendar",
                    href: CALENDAR_ADDRESS,
                    body: Html::text("Open calendar"),
                    ..ActionLink::default()
                })
                .unwrap_or(Html::EMPTY),
            );
        }
        empty
    }

    fn row(
        &self,
        editable: bool,
        clock: &Clock,
        activity: &crate::Activity,
        named: &HashMap<(&str, &str), &bilibi_records::Resolved>,
    ) -> Result<FlexRow> {
        let id = activity.id.to_string();
        let activity_cell = if self.args.editing {
            Html::text(&activity.title)
        } else {
            render(RecordLink {
                workspace: self.framed,
                kind: crate::MODULE,
                record_id: &id,
                href: &format!("/activities/{id}"),
                class: "font-medium text-ink-strong hover:underline",
                body: Html::text(&activity.title),
            })?
        };
        let about = match activity.related.as_ref() {
            Some(related) => match named.get(&(related.kind.as_str(), related.id.as_str())) {
                Some(resolved) if resolved.label.is_some() => {
                    let mut resolved = (*resolved).clone();
                    if self.args.editing {
                        resolved.path = None;
                    }
                    render(resolved.pill(format!("my-work-about-{id}"), self.framed))?
                }
                _ => Html::text("—"),
            },
            None => Html::text("—"),
        };
        let mut row = FlexRow::new(&id)
            .slot("activity", activity_cell)
            .slot("about", about);
        row.cells.insert(
            "when".into(),
            bilibi_ui::flex_table::Cell::instant(clock.instant(activity.when())),
        );
        if editable && activity.shape().closing().is_some() {
            row.actions.push(&render(IconButton {
                id: &format!("my-work-close-{id}"),
                aria_label: &format!("Mark done for {}", activity.title),
                event: "close",
                data_role: "write",
                name: "id",
                value: &id,
                class: "ui-named-action",
                ..IconButton::new("check-circle", "Mark done")
            })?);
        }
        Ok(row)
    }

    fn frame(&self, body: Html) -> Result<Html> {
        let id = self.args.id();
        render(Region {
            id: &id,
            target: true,
            timezone_request: self.zone.request(),
            body,
        })
    }
}

#[derive(Template)]
#[template(
    source = r#"<a href="{{ href }}"{% if top %} target="_top"{% endif %} class="font-medium text-ink-strong hover:underline">{{ text }}</a>"#,
    ext = "html"
)]
struct TodoLink<'a> {
    href: &'a str,
    text: &'a str,
    top: bool,
}

fn forbidden() -> Html {
    render(bilibi_ui::EmptyState::forbidden("view activities").id("my-work-forbidden"))
        .unwrap_or(Html::EMPTY)
}

/// The start of the local day eight days on: today plus the next seven.
fn window_end(now: Timestamp, zone: &str) -> Timestamp {
    let tz = TimeZone::get(zone).unwrap_or(TimeZone::UTC);
    let today = now.to_zoned(tz.clone()).date();
    today
        .checked_add(8.days())
        .ok()
        .and_then(|day| day.to_zoned(tz).ok())
        .map(|zoned| zoned.timestamp())
        .or_else(|| {
            now.checked_add(jiff::SignedDuration::from_hours(8 * 24))
                .ok()
        })
        .unwrap_or(now)
}

impl LiveState<Scope, Error> for MyWork {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let event = matches!(request.input, LiveInput::Event(_));
            if !event {
                if let Some(html) = self.cache.fresh(&self.args) {
                    return Ok(LiveBody {
                        html: html.to_owned(),
                        rows: 1,
                        ..LiveBody::default()
                    });
                }
            }
            if let LiveInput::Event(value) = request.input {
                self.handle(request.db, request.scope, request.credential, value)
                    .await?;
            }
            let body = self.view(request.db, request.scope).await?;
            Ok(LiveBody {
                html: self.cache.store(body.to_string()),
                rows: 1,
                ..LiveBody::default()
            })
        })
    }
}
