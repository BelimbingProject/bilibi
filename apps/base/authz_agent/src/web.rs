//! Tenant-facing automation consent. Both browser controls call the same
//! reviewed operation an agent calls; Authz owns the durable grant and audit.
//!
//! The page has one tab per section (`tab` in the address, so a refresh keeps
//! it), each grid keeps its own search, filters and sort in the address under
//! its own prefix, and the header's History control opens the audit trail of
//! the system-principal changes this page writes.
use crate::consent::{Kind, LIST, SET};
use bilibi_database::Db;
use bilibi_grid::KeptColumns;
mod principal;
mod rows;
mod words;
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    list_state::FILTERS_FORM,
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest, PanelSpec,
    },
    params, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant, Card, Choice, ColumnsOutcome,
    ConfirmDialog, Filter, FilterToolbar, FlashMap, FlexRow, FlexTable, Header, Html, ListColumns,
    ListSpec, ListState, LivePanelAnchor, SectionHeading, SortDir, StatusKind, Tab, TableEmpty,
    Tabs, ToolbarControl, NO_FLASH,
};
use rows::{EventRow, ScheduleRow};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

pub const PAGES: &str = "base/authz_agent.automation-pages";
pub const PATH: &str = "/authz/automation";
/// The standard History control the page mounts in its header.
const HISTORY_PANEL: &str = "automation-history";
const HISTORY_EMBED: &str = "audit.record-history";
/// Both consent and system-principal changes are written under this kind.
const HISTORY_KIND: &str = "authz.system_principal";
/// The page's views; the first is the default and leaves `tab` out of the address.
const TABS: [(&str, &str); 3] = [
    ("schedules", "Cron jobs"),
    ("events", "Event subscriptions"),
    ("principals", "System principals"),
];

fn spec(sortable: &[(&str, SortDir)], default: &str, prefix: &str) -> Arc<ListSpec> {
    ListSpec {
        sortable: sortable
            .iter()
            .map(|(key, dir)| ((*key).to_owned(), *dir))
            .collect(),
        default_sort: Some(default.to_owned()),
        param_prefix: prefix.to_owned(),
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("automation list spec")
}

static SCHEDULE_SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    spec(
        &[
            ("name", SortDir::Asc),
            ("task", SortDir::Asc),
            ("owner", SortDir::Asc),
        ],
        "name",
        "schedules_",
    )
});
static EVENT_SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    spec(
        &[
            ("subscriber", SortDir::Asc),
            ("events", SortDir::Asc),
            ("owner", SortDir::Asc),
        ],
        "subscriber",
        "events_",
    )
});

fn tab(values: &HashMap<String, String>) -> &'static str {
    TABS.iter()
        .find(|(id, _)| values.get("tab").map(String::as_str) == Some(*id))
        .map_or(TABS[0].0, |(id, _)| *id)
}

/// The sort key in force and its direction, as a list keeps them.
fn sort_of(list: &ListState, default: &str) -> (String, SortDir) {
    (
        list.sort_by.clone().unwrap_or_else(|| default.to_owned()),
        list.sort_dir.unwrap_or(SortDir::Asc),
    )
}

/// Case-insensitive order of two displayed values, in the chosen direction.
fn order(dir: SortDir, a: &str, b: &str) -> std::cmp::Ordering {
    let order = a.to_lowercase().cmp(&b.to_lowercase());
    if dir == SortDir::Desc {
        order.reverse()
    } else {
        order
    }
}

fn posted_filters(value: &Value) -> Result<HashMap<String, String>> {
    params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT).map_err(Error::refused)
}

fn schedule_columns() -> Vec<BuiltinColumn> {
    vec![
        BuiltinColumn::new("name", "Cron job").sortable("name"),
        BuiltinColumn::new("task", "Work").sortable("task"),
        BuiltinColumn::new("owner", "Owner").sortable("owner"),
    ]
}

fn event_columns() -> Vec<BuiltinColumn> {
    vec![
        BuiltinColumn::new("subscriber", "Subscription").sortable("subscriber"),
        BuiltinColumn::new("events", "Events read").sortable("events"),
        BuiltinColumn::new("owner", "Owner").sortable("owner"),
    ]
}

fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}

fn backend(error: ContractError) -> Error {
    match error {
        ContractError::Backend(error) => error,
        ContractError::Forbidden => Error::Forbidden,
        _ => Error::Internal,
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

#[derive(Clone)]
pub struct Pages {
    /// Where each account's arrangement of a list is kept.
    pub views: std::sync::Arc<bilibi_grid::PageViews>,
    pub contracts: Arc<PageContracts>,
}

impl Pages {
    async fn facts(&self, db: &mut Db, scope: &Scope) -> Result<Value> {
        let mut reply = self
            .contracts
            .read(db, scope, LIST, &json!({}))
            .await
            .map_err(backend)?;
        Ok(reply["result"].take())
    }
}

#[derive(Clone, Copy)]
struct Pending {
    kind: Kind,
    granted: bool,
}

struct State {
    pages: Pages,
    tab: &'static str,
    schedules: ListState,
    events: ListState,
    schedule_columns: KeptColumns,
    event_columns: KeptColumns,
    pending: Option<Pending>,
    principals: principal::PrincipalState,
    flash: Option<(StatusKind, String)>,
}

impl State {
    fn new(pages: Pages, query: &HashMap<String, String>) -> Result<Self> {
        let views = pages.views.clone();
        Ok(Self {
            pages,
            tab: tab(query),
            schedules: ListState::parse(query, SCHEDULE_SPEC.clone())
                .map_err(|_| Error::Internal)?,
            events: ListState::parse(query, EVENT_SPEC.clone()).map_err(|_| Error::Internal)?,
            // no table: the schedules the installed modules declare in code
            schedule_columns: KeptColumns::later(
                views.clone(),
                "base-authz-agent-schedules",
                ListColumns::mount("automation-schedules", schedule_columns())
                    .map_err(|_| Error::Internal)?,
                &Default::default(),
            ),
            // no table: the event subscriptions the installed modules declare in code
            event_columns: KeptColumns::later(
                views.clone(),
                "base-authz-agent-events",
                ListColumns::mount("automation-events", event_columns())
                    .map_err(|_| Error::Internal)?,
                &Default::default(),
            ),
            pending: None,
            principals: principal::PrincipalState::new(&views, query)?,
            flash: None,
        })
    }

    fn flash(&mut self, kind: StatusKind, message: impl Into<String>) {
        self.flash = Some((kind, message.into()));
    }

    /// Every grid's address state plus the chosen tab, as one query.
    fn query(&self) -> HashMap<String, String> {
        let mut query = self.schedules.to_params();
        query.extend(self.events.to_params());
        query.extend(self.principals.list.to_params());
        if self.tab != TABS[0].0 {
            query.insert("tab".into(), self.tab.into());
        }
        query
    }

    async fn event(&mut self, request: &mut LiveRequest<'_, Scope>, value: &Value) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        if self.principal_event(request, value).await? {
            return Ok(());
        }
        match get("type").ok_or(Error::Invalid)? {
            "schedule-filters" => self.schedules.apply_filters(&posted_filters(value)?),
            "events-filters" => self.events.apply_filters(&posted_filters(value)?),
            "schedule-grid" => {
                if let ColumnsOutcome::Sort(key) = self
                    .schedule_columns
                    .handle(
                        request.db,
                        request.scope,
                        &params::string_values_checked(value, params::FIELD_LIMIT)
                            .map_err(Error::refused)?,
                    )
                    .await
                {
                    self.schedules.next_sort(&key);
                }
            }
            "events-grid" => {
                if let ColumnsOutcome::Sort(key) = self
                    .event_columns
                    .handle(
                        request.db,
                        request.scope,
                        &params::string_values_checked(value, params::FIELD_LIMIT)
                            .map_err(Error::refused)?,
                    )
                    .await
                {
                    self.events.next_sort(&key);
                }
            }
            "clear-flash" => self.flash = None,
            "request-consent" => {
                let kind =
                    Kind::from_input(&json!({"kind":get("kind")})).map_err(|_| Error::Invalid)?;
                if !matches!(
                    (self.tab, kind),
                    ("events", Kind::Events) | ("schedules", Kind::Schedule)
                ) {
                    return Ok(());
                }
                let facts = self.pages.facts(request.db, request.scope).await?;
                let group = &facts[match kind {
                    Kind::Schedule => "schedule",
                    Kind::Events => "events",
                }];
                let granted = group["granted"].as_bool().unwrap_or(false);
                let allowed = if granted {
                    group["can_withdraw"].as_bool().unwrap_or(false)
                } else {
                    group["can_grant"].as_bool().unwrap_or(false)
                };
                if allowed
                    && group["items"]
                        .as_array()
                        .is_some_and(|items| !items.is_empty())
                {
                    self.pending = Some(Pending {
                        kind,
                        granted: !granted,
                    });
                    self.flash = None;
                } else {
                    self.flash(
                        StatusKind::Error,
                        bilibi_ui::forbidden("change automation access"),
                    );
                }
            }
            "cancel-consent" => self.pending = None,
            "confirm-consent" => {
                let Some(pending) = self.pending.take() else {
                    return Ok(());
                };
                let kind = match pending.kind {
                    Kind::Schedule => "schedule",
                    Kind::Events => "events",
                };
                let call = Call {
                    scope: request.scope,
                    credential: request.credential,
                    service: PAGES,
                    event: "confirm-consent",
                    contract: SET,
                };
                match self
                    .pages
                    .contracts
                    .submit(
                        request.db,
                        &call,
                        json!({"kind":kind,"granted":pending.granted}),
                    )
                    .await
                {
                    Ok(_) => self.flash(
                        StatusKind::Success,
                        match (pending.kind, pending.granted) {
                            (Kind::Schedule, true) => {
                                "Shared cron jobs can now run for this tenant."
                            }
                            (Kind::Schedule, false) => "Access withdrawn for all shared cron jobs.",
                            (Kind::Events, true) => {
                                "Event subscriptions can now act for this tenant."
                            }
                            (Kind::Events, false) => {
                                "Access withdrawn for all event subscriptions."
                            }
                        },
                    ),
                    Err(ContractError::Backend(
                        error @ (Error::StepUpRequired { .. } | Error::Unauthorized),
                    )) => return Err(error),
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        self.flash(
                            StatusKind::Error,
                            bilibi_ui::forbidden("change automation access"),
                        )
                    }
                    Err(_) => self.flash(
                        StatusKind::Error,
                        "Automation access could not be changed. Try again.",
                    ),
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    fn action(group: &Value, kind: Kind) -> Result<Html> {
        let granted = group["granted"].as_bool().unwrap_or(false);
        let allowed = if granted {
            group["can_withdraw"].as_bool()
        } else {
            group["can_grant"].as_bool()
        }
        .unwrap_or(false);
        let items = group["items"].as_array().map_or(0, Vec::len);
        if !allowed || items == 0 {
            return Ok(Html::EMPTY);
        }
        let label = if granted { "Withdraw" } else { "Grant" };
        render(Button {
            id: match kind {
                Kind::Schedule => "automation-schedule-action",
                Kind::Events => "automation-events-action",
            },
            event: "request-consent",
            name: "kind",
            value: match kind {
                Kind::Schedule => "schedule",
                Kind::Events => "events",
            },
            working: "Checking…",
            variant: if granted {
                ButtonVariant::Danger
            } else {
                ButtonVariant::Primary
            },
            body: Html::text(label),
            ..Button::default()
        })
    }

    fn status(group: &Value) -> Result<Html> {
        if group["granted"].as_bool().unwrap_or(false) {
            render(Badge::status(BadgeKind::Success, "Granted"))
        } else {
            render(Badge::status(BadgeKind::Warning, "Withdrawn"))
        }
    }

    fn schedule_card(&mut self, group: &Value) -> Result<(Html, usize)> {
        let search = self.schedules.search.clone();
        let (sort, dir) = sort_of(&self.schedules, "name");
        let mut rows: Vec<ScheduleRow> = group["items"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|item| {
                ScheduleRow::new(
                    text(&item["key"]),
                    text(&item["name"]),
                    text(&item["task"]),
                    text(&item["owner"]),
                )
            })
            .collect();
        let total = rows.len();
        rows.retain(|row| row.matches(&search));
        rows.sort_by(|a, b| {
            order(dir, a.sort_key(&sort), b.sort_key(&sort)).then_with(|| a.key.cmp(&b.key))
        });
        let flex: Vec<FlexRow> = rows
            .iter()
            .map(|row| {
                FlexRow::new(row.key.as_str())
                    .slot("name", Html::text(&row.name))
                    .slot("task", Html::text(&row.task))
                    .slot("owner", Html::text(&row.owner))
            })
            .collect();
        self.schedule_columns.load(&rows, |row| row.key.clone());
        let mut table = FlexTable::new(
            "automation-schedules",
            self.schedule_columns.flex_columns(),
            flex,
        )
        .sorted(self.schedules.sort_by.as_deref(), self.schedules.sort_dir);
        table.event = "schedule-grid";
        self.schedule_columns.apply_to(&mut table);
        table.caption = "Cron jobs";
        table.framed = false;
        if rows.is_empty() {
            table.empty = Some(TableEmpty::Content(Html::text(
                if self.schedules.has_filters() {
                    "No cron jobs match this search."
                } else {
                    "No cron jobs are installed."
                },
            )));
        }
        let mut body = render(SectionHeading {
            id: "automation-schedules-heading",
            title: "Consent",
            title_actions: Self::status(group)?,
            actions: Self::action(group, Kind::Schedule)?,
            ..SectionHeading::default()
        })?;
        let form = self.schedules.filters_form();
        let mut toolbar = FilterToolbar::new(
            "automation-schedule-filters",
            vec![ToolbarControl::search(
                "automation-schedule-search",
                "search",
                "Search cron jobs",
                &form["search"],
                "Search by job, work or owner",
            )],
        );
        toolbar.event = "schedule-filters";
        body.push(&render(toolbar)?);
        body.push(&render(Card {
            id: "automation-schedules-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        Ok((body, total - rows.len()))
    }

    fn events_card(&mut self, group: &Value) -> Result<(Html, usize)> {
        let search = self.events.search.clone();
        let (sort, dir) = sort_of(&self.events, "subscriber");
        let mut rows: Vec<EventRow> = group["items"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|item| {
                let events: Vec<String> = item["events"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|event| text(event).to_owned())
                    .collect();
                EventRow::new(text(&item["key"]), events, text(&item["owner"]))
            })
            .collect();
        let total = rows.len();
        rows.retain(|row| row.matches(&search));
        rows.sort_by(|a, b| {
            order(dir, a.sort_key(&sort), b.sort_key(&sort)).then_with(|| a.key.cmp(&b.key))
        });
        let flex: Vec<FlexRow> = rows
            .iter()
            .map(|row| {
                FlexRow::new(row.key.as_str())
                    .slot("subscriber", Html::text(&row.subscriber))
                    .slot("events", Html::text(&row.events))
                    .slot("owner", Html::text(&row.owner))
            })
            .collect();
        self.event_columns.load(&rows, |row| row.key.clone());
        let mut table =
            FlexTable::new("automation-events", self.event_columns.flex_columns(), flex)
                .sorted(self.events.sort_by.as_deref(), self.events.sort_dir);
        table.event = "events-grid";
        self.event_columns.apply_to(&mut table);
        table.caption = "Event subscriptions";
        table.framed = false;
        if rows.is_empty() {
            table.empty = Some(TableEmpty::Content(Html::text(
                if self.events.has_filters() {
                    "No event subscriptions match this search."
                } else {
                    "No event subscriptions are installed."
                },
            )));
        }
        let mut body = render(SectionHeading {
            id: "automation-events-heading",
            title: "Consent",
            title_actions: Self::status(group)?,
            actions: Self::action(group, Kind::Events)?,
            ..SectionHeading::default()
        })?;
        let form = self.events.filters_form();
        let mut toolbar = FilterToolbar::new(
            "automation-events-filters",
            vec![ToolbarControl::search(
                "automation-events-search",
                "search",
                "Search event subscriptions",
                &form["search"],
                "Search by subscription, event or owner",
            )],
        );
        toolbar.event = "events-filters";
        body.push(&render(toolbar)?);
        body.push(&render(Card {
            id: "automation-events-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        Ok((body, total - rows.len()))
    }

    fn tabs(&self) -> Result<Html> {
        let query = self.query();
        let paths: Vec<(String, String, &str, &str)> = TABS
            .iter()
            .map(|(id, label)| {
                let mut query = query.clone();
                query.remove("tab");
                if *id != TABS[0].0 {
                    query.insert("tab".into(), (*id).into());
                }
                (
                    format!("automation-tab-{id}"),
                    params::address(PATH, &query),
                    *id,
                    *label,
                )
            })
            .collect();
        render(Tabs {
            id: "automation-tabs",
            label: "Automation access views",
            class: "ui-after",
            tabs: paths
                .iter()
                .map(|(dom, href, id, label)| Tab {
                    id: dom.as_str(),
                    ..Tab::patch(href, label, self.tab == *id)
                })
                .collect(),
        })
    }

    async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.schedule_columns.ready(db, scope).await?;
        self.event_columns.ready(db, scope).await?;
        self.principals.columns.ready(db, scope).await?;
        let facts = self.pages.facts(db, scope).await?;
        let header = render(Header {
            title: Html::text("Automation access"),
            actions: render(LivePanelAnchor { id: HISTORY_PANEL })?,
            ..Header::default()
        })?;
        let tabs = self.tabs()?;
        let (card, hidden) = match self.tab {
            "events" => self.events_card(&facts["events"])?,
            "principals" => (self.principal_card(db, scope).await?, 0),
            _ => self.schedule_card(&facts["schedule"])?,
        };
        let principal_dialog = self.principal_dialog().await?;
        let dialog = if let Some(Pending { kind, granted }) = self.pending {
            let consequence = match (kind, granted) {
                (Kind::Schedule, true) => "Allow all shared cron jobs for this tenant?",
                (Kind::Schedule, false) => {
                    "Withdraw access for all shared cron jobs in this tenant?"
                }
                (Kind::Events, true) => "Allow all event subscriptions for this tenant?",
                (Kind::Events, false) => {
                    "Withdraw access for all event subscriptions in this tenant?"
                }
            };
            let detail = if hidden > 0 {
                format!("This includes {hidden} hidden by your search.")
            } else {
                String::new()
            };
            let confirm = ConfirmDialog {
                id: "automation-consent-confirm",
                consequence,
                detail: &detail,
                confirm: if granted { "Grant" } else { "Withdraw" },
                working: if granted {
                    "Granting…"
                } else {
                    "Withdrawing…"
                },
                confirm_event: "confirm-consent",
                cancel_event: "cancel-consent",
            };
            if granted {
                render(confirm)?
            } else {
                render(confirm.destructive())?
            }
        } else {
            Html::EMPTY
        };
        let mut flash = NO_FLASH;
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => flash.success = message,
                StatusKind::Error => flash.error = message,
                StatusKind::Warning => flash.warning = message,
                StatusKind::Info => flash.info = message,
            }
        }
        AutomationView {
            flash,
            header,
            tabs,
            cards: vec![card],
            principal_dialog,
            dialog,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

#[derive(Template)]
#[template(path = "automation_consent.html")]
struct AutomationView<'a> {
    flash: FlashMap<'a>,
    header: Html,
    tabs: Html,
    cards: Vec<Html>,
    principal_dialog: Html,
    dialog: Html,
}

impl LiveState<Scope, Error> for State {
    fn update<'a>(&'a mut self, mut request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.pending = None;
                    self.tab = tab(values);
                    self.schedules = ListState::parse(values, SCHEDULE_SPEC.clone())
                        .map_err(|_| Error::Internal)?;
                    self.events = ListState::parse(values, EVENT_SPEC.clone())
                        .map_err(|_| Error::Internal)?;
                    self.principals.list = self.principals.parse(values)?;
                }
                LiveInput::Event(value) => self.event(&mut request, value).await?,
            }
            Ok(LiveBody {
                html: self.render(request.db, request.scope).await?,
                query: self.query(),
                ..LiveBody::default()
            })
        })
    }

    /// The History control in the header reads this page's own audit trail:
    /// every allow, deny, clear or withdraw written under the one kind.
    fn panels(&self) -> Vec<PanelSpec> {
        vec![PanelSpec {
            id: HISTORY_PANEL.into(),
            embed: HISTORY_EMBED.into(),
            path: HashMap::from([
                ("panel".into(), HISTORY_PANEL.into()),
                ("kinds".into(), HISTORY_KIND.into()),
            ]),
            query: HashMap::from([
                ("title".into(), "Automation access changes".into()),
                (
                    "records".into(),
                    json!([{
                        "kind": HISTORY_KIND,
                        "title": "Automation access",
                        "name": ["principal", "capability"],
                    }])
                    .to_string(),
                ),
            ]),
        }]
    }
}

impl Page<Scope, Error> for Pages {
    fn keywords(&self, operation: &str) -> &'static [&'static str] {
        match operation {
            "index" => &["automatic work", "cron jobs", "event subscriptions"],
            _ => &[],
        }
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        (operation == "index").then_some("Automation access")
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            if request.operation != "index" {
                return Err(Error::NotFound);
            }
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut state = State::new(self.clone(), request.query)?;
            Ok(PageBody {
                html: state.render(request.db, scope).await?,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            if request.operation != "index" {
                return Ok(None);
            }
            Ok(Some(Box::new(State::new(self.clone(), request.query)?)
                as Box<dyn LiveState<Scope, Error>>))
        })
    }
}
