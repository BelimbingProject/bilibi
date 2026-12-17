//! `/system/events` (`base/events.pages`, operation `index`): the tenant's
//! event subscribers, the last event each was handed and its gap, with
//! a replay that closes it. The list follows the Sessions page.
//!
//! A subscriber's gap is read with the page: events of a name it reads that it
//! has no delivery for (recorded while it was unmounted, or before it was
//! first mounted) and deliveries still pending. Replay confirms through the
//! shared dialog: the request holds the row's subscriber and the event its gap
//! starts at, and `replay` acts on that held request, never on a client value.
//! The facade rechecks `admin.events.replay` and the tenant's step-up policy
//! in its own transaction; a refusal is a flash, a step-up the host's prompt.
use crate::{Events, SubscriberState, REPLAY};
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_authz::effective_capabilities;
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, DisplayPolicy, Format, Precision};
use bilibi_locale::Locales;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    list_state::FILTERS_FORM,
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest,
    },
    params, Badge, BadgeKind, BuiltinColumn, Card, ColumnType, ColumnsOutcome, ConfirmDialog,
    FilterToolbar, FlashMap, FlexRow, FlexTable, Header, Html, IconButton, IconKind, Instant,
    ListColumns, ListSpec, ListState, Pagination, RowMode, StatusKind, TableEmpty, ToolbarControl,
    NO_FLASH,
};
use jiff::Timestamp;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

pub const PATH: &str = "/system/events";
const PAGE_SIZES: [u64; 3] = [25, 50, 100];
const DENIED: &str = "You do not have permission to replay events.";

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        page_size_param: "per_page".into(),
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("event subscriber list spec")
});

fn builtins() -> Vec<BuiltinColumn> {
    let mut last = BuiltinColumn::new("last_delivered", "Last delivered");
    last.kind = ColumnType::Datetime;
    vec![
        BuiltinColumn::new("subscriber", "Subscriber"),
        BuiltinColumn::new("status", "Status"),
        BuiltinColumn::new("events", "Events read"),
        last,
        BuiltinColumn::new("pending", "Pending"),
        BuiltinColumn::new("missed", "Missed"),
    ]
}

/// The module's page adapter; every field is shared by mounted states.
#[derive(Clone)]
pub(crate) struct Pages {
    pub events: Arc<Events>,
    pub contracts: Arc<PageContracts>,
    pub display: Arc<DisplayPolicy>,
    pub locales: Arc<Locales>,
}

fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}
fn parse(query: &HashMap<String, String>) -> Result<ListState> {
    ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)
}

#[derive(Template)]
#[template(
    source = r#"{% import "flex_table.html" as flex %}<span class="whitespace-nowrap text-ink-muted"><span class="tabular-nums">#{{ event }}</span> {% call flex::instant(id=id, i=i) %}{% endcall %}</span>"#,
    ext = "html"
)]
struct LastCell<'a> {
    id: &'a str,
    event: i64,
    i: Instant,
}

#[derive(Template)]
#[template(
    source = r#"<span class="tabular-nums {% if count > 0 %}text-ink{% else %}text-ink-muted{% endif %}">{{ count }}</span>{% if let Some(note) = note %}<span class="block text-xs text-ink-muted">{{ note }}</span>{% endif %}"#,
    ext = "html"
)]
struct CountCell {
    count: i64,
    note: Option<String>,
}

#[derive(Template)]
#[template(
    source = r#"<span class="font-mono text-xs text-ink">{{ text }}</span>"#,
    ext = "html"
)]
struct KeyCell<'a> {
    text: &'a str,
}

#[derive(Template)]
#[template(
    source = r#"<div class="min-w-0 [overflow-wrap:anywhere]">{% for read in reads %}<span class="block font-mono text-xs text-ink-muted">{{ read.event }}</span>{% if let Some(reason) = read.reason %}<span class="block text-xs text-ink-muted">switched off: {{ reason }}</span>{% endif %}{% endfor %}</div>"#,
    ext = "html"
)]
struct NamesCell<'a> {
    reads: &'a [Read<'a>],
}

/// One event a subscriber reads, with the reason boot switched it off (ADR 46).
struct Read<'a> {
    event: &'a str,
    reason: Option<String>,
}

#[derive(Template)]
#[template(path = "events.html")]
struct IndexView<'a> {
    flash: FlashMap<'a>,
    header: Html,
    toolbar: Html,
    card: Html,
    dialog: Html,
    delivery_allowed: bool,
    can_manage_automation: bool,
    replay_note: bool,
}

/// A replay the person asked for and has not yet confirmed.
struct Request {
    subscriber: String,
    from: i64,
    missed: i64,
    pending: i64,
    held: i64,
    /// The reasons this subscription is switched off, when it is.
    off: Option<String>,
}

struct Index {
    pages: Pages,
    state: ListState,
    columns: ListColumns,
    rows_changed: bool,
    /// The subscribers last shown: a replay request names one of these.
    rows: Vec<SubscriberState>,
    request: Option<Request>,
    flash: Option<(StatusKind, String)>,
}

impl Index {
    fn new(pages: Pages, query: &HashMap<String, String>) -> Result<Self> {
        Ok(Self {
            pages,
            state: parse(query)?,
            columns: ListColumns::mount("event-subscribers", builtins())
                .map_err(|_| Error::Internal)?,
            rows_changed: true,
            rows: Vec::new(),
            request: None,
            flash: None,
        })
    }
    fn flash(&mut self, kind: StatusKind, message: impl Into<String>) {
        self.flash = Some((kind, message.into()));
    }

    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        match get("type").ok_or(Error::Invalid)? {
            "filters" => self.state.apply_filters(
                &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ),
            "page" => self.state.put_page(get("page")),
            "grid" => match self.columns.handle(
                &params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ) {
                ColumnsOutcome::Sort(_) => return Err(Error::Invalid),
                ColumnsOutcome::Update | ColumnsOutcome::Noop => self.rows_changed = false,
            },
            "clear-flash" => {
                if self
                    .flash
                    .as_ref()
                    .is_some_and(|(kind, _)| Some(kind.name()) == get("key"))
                {
                    self.flash = None;
                }
            }
            "request_replay" => {
                let key = get("key").unwrap_or_default();
                // Gone or closed since the list was drawn: the redraw shows that.
                if let Some(row) = self.rows.iter().find(|row| row.subscriber == key) {
                    if let (true, Some(from)) = (row.mounted, row.gap_from()) {
                        self.flash = None;
                        self.request = Some(Request {
                            subscriber: row.subscriber.clone(),
                            from,
                            missed: row.missed,
                            pending: row.pending,
                            held: row.held,
                            off: (!row.switched_off.is_empty()).then(|| {
                                row.switched_off
                                    .iter()
                                    .map(|off| off.reason.describe())
                                    .collect::<Vec<_>>()
                                    .join("; ")
                            }),
                        });
                    }
                }
            }
            "cancel_replay" => self.request = None,
            "replay" => {
                let Some(request) = self.request.take() else {
                    return Ok(());
                };
                let key = request.subscriber;
                let switched_off = request.off.is_some();
                // The `base.events.replay` contract, as agents call it.
                let call = Call {
                    scope,
                    credential,
                    service: crate::PAGES,
                    event: "replay",
                    contract: "base.events.replay",
                };
                let outcome = self
                    .pages
                    .contracts
                    .submit(
                        db,
                        &call,
                        json!({"subscriber": key, "from_event": request.from, "limit": 1000}),
                    )
                    .await
                    .map(|result| {
                        let replay = &result["result"];
                        let count = |field: &str| replay[field].as_i64().unwrap_or_default();
                        (count("pending"), count("created"), replay["next"].as_i64())
                    });
                match outcome {
                    Ok((0, _, _)) => self.flash(
                        StatusKind::Info,
                        format!("Nothing to replay: every event from #{} on is already delivered to {key}.", request.from),
                    ),
                    Ok((pending, created, next)) => {
                        let mut message = if switched_off {
                            format!(
                                "{pending} events queued for {key} ({created} new deliveries). This subscription is switched off, so they wait until both ends are current."
                            )
                        } else {
                            format!(
                                "{pending} events handed to {key} ({created} new deliveries). Delivery runs in the background."
                            )
                        };
                        if let Some(next) = next {
                            message.push_str(&format!(" More events remain from #{next}: replay again."));
                        }
                        self.flash(StatusKind::Success, message);
                    }
                    // Base Step-up: the host sends the browser to confirm and back.
                    Err(ContractError::Backend(
                        error @ (Error::StepUpRequired { .. } | Error::Unauthorized),
                    )) => return Err(error),
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        self.flash(StatusKind::Error, DENIED)
                    }
                    Err(ContractError::InvalidInput(fields)) if fields.contains_key("subscriber") => self.flash(
                        StatusKind::Error,
                        format!("{key} is not mounted, so nothing was replayed."),
                    ),
                    Err(_) => self.flash(
                        StatusKind::Error,
                        "The event store is unavailable; nothing was replayed.",
                    ),
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        let pages = self.pages.clone();
        let client = db.get_mut().await?;
        let locale = pages.locales.resolve(&**client, scope, None).await?.locale;
        let display = pages
            .display
            .display(&**client, scope, None, locale)
            .await?;
        let held = effective_capabilities(&**client, scope).await?;
        let can_replay = held.contains(REPLAY);
        let can_manage_automation = held.contains("admin.authz.system-principal.list");
        let mut all = pages.events.subscriber_states(client, scope).await?;
        let delivery_allowed =
            crate::operator::delivery_allowed_for(&**client, scope.tenant()).await?;
        let search = self.state.search.to_lowercase();
        if !search.is_empty() {
            all.retain(|row| row.subscriber.to_lowercase().contains(&search));
        }
        let page = self.state.paginate(&all);
        let (entries, counts) = (page.entries.to_vec(), page.counts);
        self.rows = entries;
        if self.rows_changed {
            self.columns.load(&self.rows, |row| row.subscriber.clone());
        }
        let header = render(Header {
            title: Html::text("Events"),
            subtitle: DESCRIPTION,
            ..Header::default()
        })?;
        let form = self.state.filters_form();
        let toolbar = render(FilterToolbar::new(
            "events-filters",
            vec![ToolbarControl::search(
                "events-search",
                "search",
                "Search subscribers",
                &form["search"],
                "Search by subscriber...",
            )],
        ))?;
        let compact = self.columns.mode() == RowMode::Compact;
        let mut rows = Vec::with_capacity(self.rows.len());
        let mut replay_note = false;
        for state in &self.rows {
            let dom = state.subscriber.replace(['/', '.', '_'], "-");
            let gap = state.gap_from();
            let status = if !state.mounted {
                render(Badge::status(BadgeKind::Neutral, "Not mounted"))?
            } else if !state.switched_off.is_empty() {
                render(Badge::status(BadgeKind::Warning, "Switched off"))?
            } else if !delivery_allowed && (state.pending > state.held || state.failing > 0) {
                render(Badge::status(BadgeKind::Danger, "Blocked"))?
            } else if !delivery_allowed {
                render(Badge::status(BadgeKind::Warning, "Paused"))?
            } else if state.failing > 0 {
                let label = if state.last_error.as_deref() == Some("actor_refused") {
                    "Blocked"
                } else {
                    "Failing"
                };
                render(Badge::status(BadgeKind::Danger, label))?
            } else if state.held > 0 && state.pending == state.held && state.missed == 0 {
                render(Badge::status(BadgeKind::Warning, "Held"))?
            } else if gap.is_some() {
                render(Badge::status(BadgeKind::Warning, "Gap"))?
            } else if state.missed_more {
                // The count stopped early with nothing found yet: not a
                // claim that there are none.
                render(Badge::status(BadgeKind::Neutral, "Not checked"))?
            } else {
                render(Badge::status(BadgeKind::Success, "Up to date"))?
            };
            let last = match &state.last_delivered {
                Some(last) => {
                    let id = format!("events-last-{dom}");
                    render(LastCell {
                        id: &id,
                        event: last.event_id,
                        i: instant(&display, last.delivered_at),
                    })?
                }
                None => Html::text("—"),
            };
            let pending_note = if compact {
                None
            } else if state.failing > 0 {
                let first = state.first_pending.unwrap_or_default();
                Some(match state.last_error.as_deref() {
                    Some("actor_refused") => {
                        format!("{} blocked (actor_refused), from #{first}", state.failing)
                    }
                    Some(code) => format!("{} failing ({code}), from #{first}", state.failing),
                    None => format!("{} failing, from #{first}", state.failing),
                })
            } else if !delivery_allowed && state.pending > state.held {
                Some(format!(
                    "paused, from #{}",
                    state.first_pending.unwrap_or_default()
                ))
            } else if state.held > 0 {
                let first = state.first_pending.unwrap_or_default();
                if state.held == state.pending {
                    Some(format!("held for review, from #{first}"))
                } else {
                    Some(format!("{} held for review, from #{first}", state.held))
                }
            } else if state.pending > 0 {
                Some(format!(
                    "waiting, from #{}",
                    state.first_pending.unwrap_or_default()
                ))
            } else {
                None
            };
            let missed_note = match (state.first_missed, state.missed_more) {
                _ if compact => None,
                (Some(first), true) => Some(format!("or more, from #{first}")),
                (Some(first), false) => Some(format!("from #{first}")),
                (None, true) => Some("or more".to_owned()),
                (None, false) => None,
            };
            let missed = render(CountCell {
                count: state.missed,
                note: missed_note,
            })?;
            let actions = if can_replay && state.mounted && gap.is_some() {
                let id = format!("events-replay-{dom}");
                render(IconButton {
                    id: &id,
                    kind: IconKind::Neutral,
                    event: "request_replay",
                    name: "key",
                    value: &state.subscriber,
                    ..IconButton::new("refresh", "Replay events")
                })?
            } else {
                replay_note |= state.mounted && gap.is_some();
                Html::EMPTY
            };
            let mut row = FlexRow::new(state.subscriber.clone())
                .slot(
                    "subscriber",
                    render(KeyCell {
                        text: &state.subscriber,
                    })?,
                )
                .slot("status", status)
                .slot(
                    "events",
                    render(NamesCell {
                        reads: &state
                            .events
                            .iter()
                            .map(|event| Read {
                                event,
                                reason: state
                                    .switched_off
                                    .iter()
                                    .find(|off| off.event == *event)
                                    .map(|off| off.reason.describe()),
                            })
                            .collect::<Vec<_>>(),
                    })?,
                )
                .slot("last_delivered", last)
                .slot(
                    "pending",
                    render(CountCell {
                        count: state.pending,
                        note: pending_note,
                    })?,
                )
                .slot("missed", missed);
            row.dom_id = Some(format!("events-{dom}"));
            row.actions = actions;
            rows.push(row);
        }
        let mut table =
            FlexTable::new("event-subscribers", self.columns.flex_columns(), rows).counts(counts);
        table.zoom = self.columns.zoom;
        table.suggestions = self.columns.flex_suggestions();
        table.caption = "Event subscribers";
        table.framed = false;
        table.actions = can_replay;
        if counts.total_entries == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(if search.is_empty() {
                "No event deliveries yet."
            } else {
                "No subscribers match this search."
            })));
        }
        let mut body = render(table)?;
        body.push(&render(Pagination::new(
            "events-pagination",
            counts,
            &PAGE_SIZES,
        ))?);
        let card = render(Card {
            id: "events-card",
            inner_class: "p-0",
            body,
            ..Card::default()
        })?;
        let dialog = match &self.request {
            Some(request) => {
                let consequence = format!(
                    "Replay events to {} from event #{}?",
                    request.subscriber, request.from
                );
                let mut detail = format!(
                    "{} missed events will be sent and {} waiting deliveries retried. Previously delivered events are skipped. The subscriber will act on each replayed event as if it just happened.",
                    request.missed, request.pending
                );
                if request.held > 0 {
                    detail.push_str(&format!(
                        " Includes {} pre-upgrade deliveries held for review.",
                        request.held
                    ));
                }
                if let Some(off) = &request.off {
                    detail.push_str(&format!(
                        " This subscription is switched off ({off}), so replayed deliveries wait until both ends are current."
                    ));
                }
                if !delivery_allowed {
                    detail.push_str(
                        " Event delivery is currently paused for this organisation; allow event subscriptions on Automation access so replayed deliveries are not refused.",
                    );
                }
                render(ConfirmDialog {
                    id: "events-replay-confirm",
                    consequence: &consequence,
                    detail: &detail,
                    confirm: "Replay",
                    working: "Replaying…",
                    confirm_event: "replay",
                    cancel_event: "cancel_replay",
                })?
            }
            None => Html::EMPTY,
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
        IndexView {
            flash,
            header,
            toolbar,
            card,
            dialog,
            delivery_allowed,
            can_manage_automation,
            replay_note,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

fn instant(display: &DisplayContext, at: Timestamp) -> Instant {
    let rendered = display.render(at, Format::DateTime, Precision::Minute);
    Instant::new(
        &rendered.iso,
        &rendered.text,
        &rendered.company,
        &rendered.utc,
        rendered.mode.as_str(),
    )
}

impl LiveState<Scope, Error> for Index {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            self.rows_changed = true;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => self.state = parse(values)?,
                LiveInput::Event(value) => {
                    self.event(request.db, request.scope, request.credential, value)
                        .await?
                }
            }
            let html = self.render(request.db, request.scope).await?;
            Ok(LiveBody {
                html,
                query: self.state.to_params(),
                rows: self.rows.len(),
                ..LiveBody::default()
            })
        })
    }
}

/// The line under the page title, shared with `Page::description` so page search matches it.
const DESCRIPTION: &str = "Check that each part of the system has received its events.";
impl Page<Scope, Error> for Pages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        (operation == "index").then_some(DESCRIPTION)
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        (operation == "index").then_some("Events")
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            if request.operation != "index" {
                return Err(Error::NotFound);
            }
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut index = Index::new(self.clone(), request.query)?;
            let html = index.render(request.db, scope).await?;
            Ok(PageBody {
                html,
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
            let state: Box<dyn LiveState<Scope, Error>> =
                Box::new(Index::new(self.clone(), request.query)?);
            Ok(Some(state))
        })
    }
}
