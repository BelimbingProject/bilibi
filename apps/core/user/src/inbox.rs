//! `/notifications` and the shell's bell
//! (`NotificationBellComponent`). Both read and write only the sealed actor's
//! own notifications through `crate::notifications`, and both subscribe to
//! that account's committed changes: a notification arriving for someone else
//! never wakes them, and the bell's wake re-renders the bell alone, so a draft
//! on the page underneath is never touched by a notification.
use crate::{
    notification_agent::{MARK_ALL_READ, MARK_READ},
    notifications::{self, Status},
    web::Pages,
    UserService,
};
use askama::Template;
use bilibi_agent_api::{page::Call, Error as ContractError};
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_datetime::{DisplayContext, Format, Precision};
use bilibi_grid::KeptColumns;
use bilibi_security::Scope;
use bilibi_ui::{
    list_state::FILTERS_FORM,
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, PageBody, Subscription},
    params, BuiltinColumn, Button, EmptyState, Filter, FlashMap, FlexRow, FlexTable, Header, Html,
    Icon, IconButton, ListColumns, ListSpec, ListState, PageCounts, Pagination, SectionHeading,
    Tab, TableEmpty, Tabs,
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
    time::SystemTime,
};

bilibi_table_columns::table_columns! { "core/user",
    static NOTIFICATIONS = bilibi_table_columns::TableColumns::new("notifications")
        .labels(&[("url", "Link"), ("read_at", "Read at")])
        .shown(&[
            ("title", "notification"),
            ("created_at", "created"),
        ])
        .exclude(&[("user_id", "Every row is the reader's own")]);
}

const STAFF_PATH: &str = "/notifications";
/// The customer's own notifications on the portal, mounted by Core Portal.
pub const PORTAL_PATH: &str = "/portal/notifications";
const PORTAL_MARK_READ: &str = "core.user.portal.notification.mark_read";
const PORTAL_MARK_ALL_READ: &str = "core.user.portal.notification.mark_all_read";
const PAGE_SIZES: [u64; 4] = [25, 50, 100, 300];
const ALL_READ: &str = "All notifications marked as read.";

/// Query names: `filter`, `page`, `per_page`.
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        page_size_param: "per_page".into(),
        filters: [("filter".into(), Filter::one_of(&Status::KEYS, "all"))].into(),
        omit_blank: vec!["search".into()],
        ..ListSpec::default()
    }
    .shared()
    .expect("notifications list spec")
});

fn fragment(rendered: askama::Result<Html>) -> Result<Html> {
    rendered.map_err(|_| Error::Internal)
}

/// A stored id travels as a button value; anything else is a bad intent.
fn notification_id(value: &str) -> Result<i64> {
    params::positive_id(Some(value)).ok_or(Error::Invalid)
}

fn contract_error(error: ContractError) -> Error {
    match error {
        ContractError::Backend(error) => error,
        ContractError::Forbidden => Error::Forbidden,
        _ => Error::Invalid,
    }
}

// ---- Bell -------------------------------------------------------------------

mod bell;
mod compose;
use bell::bell_html;

pub(crate) async fn render_bell(db: &mut Db, pages: &Pages, scope: &Scope) -> Result<PageBody> {
    Ok(PageBody {
        html: bell_html(db, &pages.users, scope, true, false).await?,
        live: true,
        title: None,
    })
}

pub(crate) fn mount_bell(pages: &Pages) -> Box<dyn LiveState<Scope, Error>> {
    Box::new(Bell {
        users: pages.users.clone(),
        contracts: pages.contracts.clone(),
        todo_tab: true,
        loaded: false,
    })
}

struct Bell {
    users: Arc<UserService>,
    contracts: Arc<bilibi_agent_api::page::PageContracts>,
    todo_tab: bool,
    loaded: bool,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum BellEvent {
    RefreshTodos,
    TodoTab,
    NotificationsTab,
    MarkAllRead,
    Visit { id: String },
}

impl LiveState<Scope, Error> for Bell {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut redirect = None;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(_) => return Err(Error::Invalid),
                LiveInput::Event(value) => {
                    match BellEvent::deserialize(value).map_err(|_| Error::Invalid)? {
                        BellEvent::RefreshTodos => self.loaded = true,
                        BellEvent::TodoTab => {
                            self.todo_tab = true;
                            self.loaded = true;
                        }
                        BellEvent::NotificationsTab => self.todo_tab = false,
                        BellEvent::MarkAllRead => {
                            self.contracts
                                .submit(
                                    request.db,
                                    &Call {
                                        scope: request.scope,
                                        credential: request.credential,
                                        service: "core/user.pages",
                                        event: "mark_all_read",
                                        contract: MARK_ALL_READ,
                                    },
                                    serde_json::json!({}),
                                )
                                .await
                                .map_err(contract_error)?;
                        }
                        BellEvent::Visit { id } => {
                            let output = self
                                .contracts
                                .submit(
                                    request.db,
                                    &Call {
                                        scope: request.scope,
                                        credential: request.credential,
                                        service: "core/user.pages",
                                        event: "visit",
                                        contract: MARK_READ,
                                    },
                                    serde_json::json!({"notification_id":notification_id(&id)?}),
                                )
                                .await
                                .map_err(contract_error)?;
                            redirect = output["result"]["url"].as_str().map(str::to_owned);
                        }
                    }
                }
            }
            Ok(LiveBody {
                html: bell_html(
                    request.db,
                    &self.users,
                    request.scope,
                    self.todo_tab,
                    self.loaded,
                )
                .await?,
                redirect,
                ..LiveBody::default()
            })
        })
    }
    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![self.users.notifications.subscribe()]
    }
}

// ---- /notifications -----------------------------------------------------------

fn instant(display: &DisplayContext, at: SystemTime) -> Result<bilibi_ui::flex_table::Instant> {
    let timestamp = jiff::Timestamp::try_from(at).map_err(|_| Error::Internal)?;
    let rendered = display.render(timestamp, Format::DateTime, Precision::Minute);
    Ok(bilibi_ui::flex_table::Instant::new(
        &rendered.iso,
        &rendered.text,
        &rendered.company,
        &rendered.utc,
        rendered.mode.as_str(),
    ))
}

fn inbox_columns() -> Result<ListColumns> {
    // columns: NOTIFICATIONS
    ListColumns::mount(
        "notifications-list",
        vec![
            BuiltinColumn::new("notification", "Notification"),
            BuiltinColumn::new("status", "Status"),
            BuiltinColumn::new("created", "Created"),
        ],
    )
    .map_err(|_| Error::Internal)
}

#[derive(Template)]
#[template(path = "notifications.html")]
struct InboxView<'a> {
    flash: FlashMap<'a>,
    header: Html,
    tabs: Html,
    table: Html,
    compose: Html,
}

/// The list at `base`: `/notifications` for staff, [`PORTAL_PATH`] for a
/// customer. Both read only the sealed account's own rows.
async fn render_inbox(
    db: &mut Db,
    users: &UserService,
    scope: &Scope,
    base: &str,
    list: &mut ListState,
    columns: &mut ListColumns,
    feedback: (FlashMap<'_>, Html),
) -> Result<String> {
    let client = db.get().await?;
    let client = &**client;
    let status = Status::parse(list.filters.get("filter").map_or("all", String::as_str));
    let limit = i64::try_from(list.page_size).map_err(|_| Error::Invalid)?;
    let offset = i64::try_from(list.offset()).map_err(|_| Error::Invalid)?;
    let page = notifications::page(
        client,
        scope,
        notifications::PageRequest::Inbox(status),
        limit,
        offset,
    )
    .await?;
    let unread = page.unread.ok_or(Error::Internal)?;
    let total = u64::try_from(page.total).map_err(|_| Error::Internal)?;
    let effective_offset = u64::try_from(page.offset).map_err(|_| Error::Internal)?;
    list.page = effective_offset / list.page_size + 1;
    let display = users
        .display
        .for_actor(client, scope, &users.locales, None)
        .await?;
    let rows = page
        .items
        .into_iter()
        .map(|item| {
            let icon = item.icon.clone().unwrap_or_else(|| "notify".into());
            let id = item.id.to_string();
            let mut title = fragment(Html::render(&Icon {
                name: &icon,
                class: "size-4",
            }))?;
            title.push(&Html::text(&item.title));
            let content = if columns.mode() == bilibi_ui::RowMode::Compact {
                title
            } else {
                fragment(Html::render(&SectionHeading {
                    title: &item.title,
                    title_actions: fragment(Html::render(&Icon {
                        name: &icon,
                        class: "size-4",
                    }))?,
                    description: &item.body,
                    ..SectionHeading::default()
                }))?
            };
            let mut row = FlexRow::new(&id).slot("notification", content).slot(
                "status",
                Html::text(if item.read { "Read" } else { "Unread" }),
            );
            row.cells.insert(
                "created".into(),
                bilibi_ui::flex_table::Cell::instant(instant(&display, item.created_at)?),
            );
            // The shared typed timestamp renderer owns the clock hook.
            if item.url.is_some() {
                row.actions.push(&fragment(Html::render(&IconButton {
                    id: &format!("visit-{id}"),
                    event: "visit",
                    data_role: "write",
                    name: "id",
                    value: &id,
                    ..IconButton::new("view", "View details")
                }))?);
            }
            if !item.read {
                row.actions.push(&fragment(Html::render(&IconButton {
                    id: &format!("mark-read-{id}"),
                    event: "mark_read",
                    data_role: "write",
                    name: "id",
                    value: &id,
                    ..IconButton::new("success", "Mark read")
                }))?);
            }
            row.dom_id = Some(format!("notifications-{id}"));
            Ok(row)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut actions = Html::EMPTY;
    if unread > 0 {
        let mut body = fragment(Html::render(&Icon {
            name: "confirm",
            class: "size-3.5 mr-1",
        }))?;
        body.push(&Html::text("Mark all as read"));
        actions.push(&fragment(Html::render(&Button {
            id: "mark-all-read-btn",
            button_type: "button",
            event: "mark_all_read",
            working: "Marking…",
            body,
            ..Button::default()
        }))?);
    }
    if base == STAFF_PATH {
        if crate::alerts::own(scope).is_ok()
            && bilibi_authz::holds_proof(client, scope, crate::alert_agent::SEND).await?
        {
            actions.push(&fragment(Html::render(&Button {
                id: "compose-alert",
                button_type: "button",
                event: "open_alert",
                body: Html::text("Alert"),
                ..Default::default()
            }))?);
        }
        actions.push(&fragment(Html::render(&Button {
            id: "notification-settings-btn",
            href: crate::alerts::SETTINGS_PATH,
            body: Html::text("Settings"),
            ..Button::default()
        }))?);
    }
    let header = fragment(Html::render(&Header {
        title: Html::text("Notifications"),
        subtitle: "",
        title_actions: Html::EMPTY,
        actions,
    }))?;
    let counts = PageCounts::new(list.page, list.page_size, total);
    let addresses: Vec<_> = ["all", "unread", "read"]
        .iter()
        .map(|filter| format!("{base}?filter={filter}&page=1&per_page={}", list.page_size))
        .collect();
    let unread_label = if unread > 0 {
        format!("Unread ({unread})")
    } else {
        "Unread".into()
    };
    let mut tabs = Tabs {
        id: "notifications-tabs",
        label: "Notifications",
        ..Tabs::default()
    };
    for ((filter, label), href) in [
        ("all", "All"),
        ("unread", unread_label.as_str()),
        ("read", "Read"),
    ]
    .into_iter()
    .zip(&addresses)
    {
        let mut tab = Tab::patch(href, label, status.key() == filter);
        tab.id = match filter {
            "all" => "filter-all-tab",
            "unread" => "filter-unread-tab",
            _ => "filter-read-tab",
        };
        tabs.tabs.push(tab);
    }
    let ids: Vec<String> = rows.iter().map(|row| row.key.clone()).collect();
    NOTIFICATIONS.load(db, scope, columns, ids).await?;
    let mut views = columns.flex_columns();
    if let Some(created) = views.iter_mut().find(|column| column.id == "created") {
        created.kind = bilibi_ui::flex_table::ColumnKind::Field;
    }
    let mut table = FlexTable::new("notifications-list", views, rows).pagination(Pagination::new(
        "notifications-pagination",
        counts,
        &PAGE_SIZES,
    ));
    columns.apply_to(&mut table);
    table.actions = true;
    table.empty = Some(TableEmpty::State(
        EmptyState::missing("No notifications", "").id("notifications-empty"),
    ));
    InboxView {
        compose: feedback.1,
        flash: feedback.0,
        header,
        tabs: fragment(Html::render(&tabs))?,
        table: fragment(Html::render(&table))?,
    }
    .render()
    .map_err(|_| Error::Internal)
}

fn parse(query: &HashMap<String, String>) -> Result<ListState> {
    ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)
}

pub(crate) async fn render_page(
    db: &mut Db,
    pages: &Pages,
    scope: &Scope,
    query: &HashMap<String, String>,
) -> Result<PageBody> {
    let mut list = parse(query)?;
    let mut columns = KeptColumns::open(
        pages.views.clone(),
        db,
        scope,
        KEPT,
        inbox_columns()?,
        query,
    )
    .await?;
    Ok(PageBody {
        html: render_inbox(
            db,
            &pages.users,
            scope,
            STAFF_PATH,
            &mut list,
            &mut columns,
            (FlashMap::default(), Html::EMPTY),
        )
        .await?,
        live: true,
        title: None,
    })
}

pub(crate) fn mount_page(
    pages: &Pages,
    query: &HashMap<String, String>,
) -> Result<Box<dyn LiveState<Scope, Error>>> {
    Ok(Box::new(Inbox {
        door: Door::Staff(pages.contracts.clone()),
        users: pages.users.clone(),
        list: parse(query)?,
        columns: InboxColumns::Kept(KeptColumns::later(
            pages.views.clone(),
            KEPT,
            inbox_columns()?,
            query,
        )),
        all_read: false,
        compose: None,
        sent: false,
    }))
}

/// How the page writes. Staff go through the contracts agents call; a
/// customer has none (ADR 16) and writes as themselves through this module.
enum Door {
    Staff(Arc<bilibi_agent_api::page::PageContracts>),
    Portal,
}

/// The inbox's columns: a staff account keeps what it arranged, a customer's
/// stay in the page's address.
enum InboxColumns {
    Kept(KeptColumns),
    Address(ListColumns),
}

impl InboxColumns {
    fn list(&mut self) -> &mut ListColumns {
        match self {
            Self::Kept(columns) => columns,
            Self::Address(columns) => columns,
        }
    }
}

/// The key the staff inbox's columns are kept under.
const KEPT: &str = "core-user-notifications";

struct Inbox {
    door: Door,
    users: Arc<UserService>,
    list: ListState,
    columns: InboxColumns,
    /// The "all marked as read" flash, shown until dismissed.
    all_read: bool,
    compose: Option<compose::Compose>,
    sent: bool,
}

impl Inbox {
    /// Marks one of the account's own notifications read and answers the
    /// address it links to, if any.
    async fn mark_read(
        &self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &'static str,
        id: i64,
    ) -> Result<Option<String>> {
        match &self.door {
            Door::Staff(contracts) => {
                let output = contracts
                    .submit(
                        db,
                        &Call {
                            scope,
                            credential,
                            service: "core/user.pages",
                            event,
                            contract: MARK_READ,
                        },
                        serde_json::json!({"notification_id":id}),
                    )
                    .await
                    .map_err(contract_error)?;
                Ok(output["result"]["url"].as_str().map(str::to_owned))
            }
            Door::Portal => {
                let client = db.get_mut().await?;
                let mut tx = self
                    .users
                    .mutations
                    .begin(client, scope.mutation_context(PORTAL_MARK_READ))
                    .await?;
                let item =
                    notifications::mark_read_in(&mut tx, scope, id, &self.users.notifications)
                        .await?;
                tx.commit().await?;
                // A customer follows only a link into their own portal.
                Ok(item
                    .url
                    .filter(|url| crate::portal_return_path(url).is_some()))
            }
        }
    }
    /// The pagination posts `filters` (its rows-per-page
    /// form) and `page`.
    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<Option<String>> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        match get("type").ok_or(Error::Invalid)? {
            "open_alert" | "choose_recipient" | "cancel_recipient" | "search_recipient"
            | "pick_recipient" | "send_alert" => {
                let Door::Staff(contracts) = &self.door else {
                    return Err(Error::Forbidden);
                };
                if get("type") == Some("open_alert") {
                    crate::alerts::own(scope)?;
                    bilibi_authz::authorize_key(
                        &**db.get().await?,
                        scope,
                        crate::alert_agent::SEND,
                    )
                    .await?;
                    self.compose = Some(compose::Compose::open());
                    self.sent = false;
                    self.all_read = false;
                } else if self
                    .compose
                    .as_mut()
                    .ok_or(Error::Invalid)?
                    .event(contracts, db, scope, credential, value)
                    .await?
                {
                    self.compose = None;
                    self.sent = true;
                }
            }
            "close_alert" => self.compose = None,
            "mark_read" => {
                let id = notification_id(get("id").ok_or(Error::Invalid)?)?;
                self.mark_read(db, scope, credential, "mark_read", id)
                    .await?;
            }
            "visit" => {
                let id = notification_id(get("id").ok_or(Error::Invalid)?)?;
                return self.mark_read(db, scope, credential, "visit", id).await;
            }
            "mark_all_read" => {
                match &self.door {
                    Door::Staff(contracts) => {
                        contracts
                            .submit(
                                db,
                                &Call {
                                    scope,
                                    credential,
                                    service: "core/user.pages",
                                    event: "mark_all_read",
                                    contract: MARK_ALL_READ,
                                },
                                serde_json::json!({}),
                            )
                            .await
                            .map_err(contract_error)?;
                    }
                    Door::Portal => {
                        let client = db.get_mut().await?;
                        let mut tx = self
                            .users
                            .mutations
                            .begin(client, scope.mutation_context(PORTAL_MARK_ALL_READ))
                            .await?;
                        notifications::mark_all_read_in(&mut tx, scope, &self.users.notifications)
                            .await?;
                        tx.commit().await?;
                    }
                }
                self.all_read = true;
            }
            "filters" => self.list.apply_filters(
                &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ),
            "page" => self.list.put_page(get("page")),
            "grid" => {
                let values = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                match &mut self.columns {
                    InboxColumns::Kept(columns) => {
                        columns.handle(db, scope, &values).await;
                    }
                    InboxColumns::Address(columns) => {
                        columns.handle(&values);
                    }
                }
            }
            "clear-flash" => {
                self.all_read = false;
                self.sent = false;
            }
            _ => return Err(Error::Invalid),
        }
        Ok(None)
    }
}

impl LiveState<Scope, Error> for Inbox {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let notice_before = self.all_read;
            let mut redirect = None;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    match &mut self.columns {
                        InboxColumns::Kept(columns) => columns.at_address(values),
                        InboxColumns::Address(columns) => columns.from_params(values),
                    }
                    self.list = parse(values)?
                }
                LiveInput::Event(value) => {
                    redirect = self
                        .event(request.db, request.scope, request.credential, value)
                        .await?
                }
            }
            let flash = FlashMap {
                success: if self.all_read {
                    ALL_READ
                } else if self.sent {
                    "Added to their notifications."
                } else {
                    ""
                },
                ..FlashMap::default()
            };
            let compose = match &self.compose {
                Some(c) => c.render(request.db, request.scope).await?,
                None => Html::EMPTY,
            };
            if let InboxColumns::Kept(columns) = &mut self.columns {
                columns.ready(request.db, request.scope).await?;
            }
            let html = render_inbox(
                request.db,
                &self.users,
                request.scope,
                match self.door {
                    Door::Staff(_) => STAFF_PATH,
                    Door::Portal => PORTAL_PATH,
                },
                &mut self.list,
                self.columns.list(),
                (flash, compose),
            )
            .await?;
            Ok(LiveBody {
                html,
                query: match &self.columns {
                    InboxColumns::Kept(columns) => columns.query(self.list.to_params()),
                    InboxColumns::Address(columns) => {
                        let mut query = self.list.to_params();
                        query.extend(columns.to_params());
                        query
                    }
                },
                notice: if self.all_read && !notice_before {
                    Some((bilibi_ui::StatusKind::Success, ALL_READ.into()))
                } else {
                    None
                },
                redirect,
                ..LiveBody::default()
            })
        })
    }
    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![self.users.notifications.subscribe()]
    }
}

/// A customer's notifications on the portal ([`PORTAL_PATH`]): the staff
/// list over the customer's own sealed scope. It reads and marks read only
/// that account's rows, audited as the customer, and follows a notification's
/// link only into the portal. Core Portal mounts it and asks for its own
/// capability first.
pub struct PortalNotifications(Inbox);
impl PortalNotifications {
    pub fn new(users: Arc<UserService>, query: &HashMap<String, String>) -> Result<Self> {
        let mut columns = inbox_columns()?;
        columns.from_params(query);
        Ok(Self(Inbox {
            door: Door::Portal,
            users,
            list: parse(query)?,
            columns: InboxColumns::Address(columns),
            all_read: false,
            compose: None,
            sent: false,
        }))
    }
    /// How many notifications the customer has not read, for the portal home.
    pub async fn unread(db: &Db, portal: &bilibi_tenancy::PortalScope) -> Result<i64> {
        let client = db.get().await?;
        notifications::unread(&**client, portal.scope()).await
    }
}
impl LiveState<bilibi_tenancy::PortalScope, Error> for PortalNotifications {
    fn update<'a>(
        &'a mut self,
        request: LiveRequest<'a, bilibi_tenancy::PortalScope>,
    ) -> LiveFuture<'a, Error> {
        let LiveRequest {
            scope,
            credential,
            input,
            db,
        } = request;
        self.0.update(LiveRequest {
            db,
            scope: scope.scope(),
            credential,
            input,
        })
    }
    fn subscriptions(&mut self) -> Vec<Subscription> {
        self.0.subscriptions()
    }
}
