//! The home panel "My work": the signed-in person's open tasks and planned
//! calls and meetings, overdue first, then today, then the next seven days.
//! Close uses the same contract as the Activities panel.
use super::{event, refusal, render, sentences, BrowserZone, Clock, Pages, Refusal, Region};
use crate::contributions::CALENDAR_ADDRESS;
use crate::Reference;
use bilibi_dashboard::{PanelArgs, PanelCache};
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    lists::RecordLink, page::*, params, ActionLink, BuiltinColumn, ConfirmDialog, FlexRow,
    FlexTable, Html, IconButton, ListColumns, NoticeKind, PanelNotice, SectionHeading, TableEmpty,
};
use jiff::{tz::TimeZone, Timestamp, ToSpan};
use serde_json::{json, Value};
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
    columns: ListColumns,
    zone: BrowserZone,
    confirm: Option<(i64, String, i64)>,
    notice: Option<(NoticeKind, String)>,
    framed: bool,
}

impl MyWork {
    pub fn new(pages: Pages, request: &PageRequest<'_, Scope>) -> Result<Self> {
        Ok(Self {
            pages,
            args: PanelArgs::from_request(request)?,
            cache: PanelCache::default(),
            // columns: WORK
            columns: ListColumns::mount(
                "my-work",
                vec![
                    BuiltinColumn::new("when", "When"),
                    BuiltinColumn::new("activity", "Activity"),
                    BuiltinColumn::new("about", "About"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            zone: BrowserZone::new(),
            confirm: None,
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
            "grid" => {
                let values = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.columns.handle(&values);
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
                        Ok(_) => (NoticeKind::Success, format!("“{title}” closed.")),
                        Err(error) => match refusal(
                            error,
                            "You do not have permission to close this activity.",
                            "The activity was not closed. Try again.",
                        )? {
                            Refusal::Message(message) => (NoticeKind::Error, message),
                            Refusal::Fields(fields) => (NoticeKind::Error, sentences(&fields)),
                        },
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
        let until = window_end(Timestamp::now(), &clock.zone);
        let work = match self.pages.activities.my_work(db, scope, until).await {
            Ok(work) => work,
            Err(Error::Forbidden) => return self.frame(forbidden()),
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
        let mut rows = Vec::with_capacity(work.entries.len());
        for activity in &work.entries {
            rows.push(self.row(db, scope, &clock, activity, &named).await?);
        }
        let mut body = render(SectionHeading {
            id: "my-work-heading",
            title: "My work",
            description: "Overdue first, then today and the next 7 days.",
            ..SectionHeading::default()
        })?;
        if let Some((kind, message)) = &self.notice {
            body.push(&render(PanelNotice {
                id: "my-work-notice",
                kind: *kind,
                dismiss_event: "clear_notice",
                class: "mb-2",
                body: Html::text(message),
            })?);
        }
        WORK.load(
            db,
            scope,
            &mut self.columns,
            work.entries.iter().map(|activity| activity.id),
        )
        .await?;
        let mut table = FlexTable::new("my-work", self.columns.flex_columns(), rows)
            .phone_columns(&["activity", "when", "about"]);
        self.columns.apply_to(&mut table);
        table.caption = "My work";
        table.framed = false;
        table.actions = true;
        table.empty = Some(TableEmpty::Content(render(self.empty())?));
        body.push(&render(table)?);
        if work.total > work.entries.len() as i64 && !self.args.editing {
            body.push(&render(ActionLink {
                id: "my-work-all",
                href: "/activities?display=list&mine=todo",
                body: Html::text("View all on Calendar"),
                ..ActionLink::default()
            })?);
        }
        if let Some((_, title, _)) = &self.confirm {
            body.push(&render(ConfirmDialog {
                id: "my-work-confirm",
                consequence: &format!("“{title}” will be closed."),
                detail: "A call or meeting is marked held, a task completed.",
                confirm: "Close",
                working: "Closing…",
                confirm_event: "close",
                cancel_event: "cancel_close",
            })?);
        }
        self.frame(body)
    }

    fn empty(&self) -> bilibi_ui::EmptyState {
        let mut empty = bilibi_ui::EmptyState::missing(
            "Nothing is due.",
            "Add a task, call or meeting on Calendar. It shows here when it is overdue, due today or due within 7 days.",
        )
        .id("my-work-empty");
        if !self.args.editing {
            empty = empty.action(
                render(ActionLink {
                    id: "my-work-calendar",
                    href: CALENDAR_ADDRESS,
                    body: Html::text("Open Calendar"),
                    ..ActionLink::default()
                })
                .unwrap_or(Html::EMPTY),
            );
        }
        empty
    }

    async fn row(
        &self,
        db: &Db,
        scope: &Scope,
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
        if !self.args.editing
            && activity.shape().closing().is_some()
            && self.pages.activities.may_edit(db, scope, activity).await?
        {
            row.actions.push(&render(IconButton {
                id: &format!("my-work-close-{id}"),
                event: "request_close",
                name: "id",
                value: &id,
                ..IconButton::new("check-circle", "Close")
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
