//! Staff-facing AI Chat pages: `/ai/chat` (FlexTable conversation list on
//! `ListState`) and `/ai/chat/{id}` (live conversation thread + `@handle`
//! composer).
use crate::{
    tenant_switch,
    web::{instant, Instant, Pages},
    OAuthError,
};
use askama::Template;
use bilibi_agent_api::ChatError;
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    list_state::FILTERS_FORM,
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, Subscription},
    params, ActionLink, BackLink, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant,
    EmptyState, Field, FilterToolbar, FlashMap, FlexRow, FlexTable, Html, InputKind, ListColumns,
    ListSpec, ListState, MentionChoice, MentionInput, MessageThread, PageCounts, Pagination,
    StatusKind, TableEmpty, ThreadMessage, ToolbarControl, NO_FLASH,
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, LazyLock,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub(crate) const CHAT_LIST_PATH: &str = "/ai/chat";
pub(crate) const CHAT_DESCRIPTION: &str = "Talk with your own connected AI bots.";
const PAGE_SIZES: [u64; 3] = [25, 50, 100];

static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        ..ListSpec::default()
    }
    .shared()
    .expect("chat list spec")
});

fn chat_columns() -> Result<ListColumns> {
    ListColumns::mount(
        "agent-chat-list",
        vec![
            BuiltinColumn::new("title", "Conversation"),
            BuiltinColumn::new("app", "Last AI bot"),
            BuiltinColumn::new("messages", "Messages"),
            BuiltinColumn::new("status", "Last status"),
            BuiltinColumn::new("updated", "Updated"),
        ],
    )
    .map_err(|_| Error::Internal)
}

#[derive(Clone, Copy)]
struct LocalFlash {
    kind: StatusKind,
    message: &'static str,
}

fn flash_map(flash: Option<LocalFlash>) -> FlashMap<'static> {
    let mut messages = NO_FLASH;
    if let Some(flash) = flash {
        match flash.kind {
            StatusKind::Success => messages.success = flash.message,
            StatusKind::Error => messages.error = flash.message,
            StatusKind::Warning => messages.warning = flash.message,
            StatusKind::Info => messages.info = flash.message,
        }
    }
    messages
}

#[derive(Template)]
#[template(
    source = r#"{% import "datetime.html" as time %}{% call time::datetime(instant=instant) %}{% endcall %}"#,
    ext = "html"
)]
struct ChatInstant {
    instant: Instant,
}

#[derive(Template)]
#[template(
    source = r#"{% import "lists.html" as lists %}{% call lists::record_link(workspace=workspace, kind="chat", record_id=record_id, href=href) %}{{ label }}{% endcall %}"#,
    ext = "html"
)]
struct RecordLink<'a> {
    href: &'a str,
    label: &'a str,
    record_id: &'a str,
    workspace: bool,
}

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::button(id="chat-send-btn", button_type="submit", variant=bilibi_ui::ButtonVariant::Primary, working="Sending…") %}Send{% endcall %}"#,
    ext = "html"
)]
struct SendActions;

#[derive(Template)]
#[template(path = "chat_list.html")]
struct ChatListView {
    flash: FlashMap<'static>,
    subtitle: String,
    header_actions: Html,
    tenant_ai_enabled: bool,
    unavailable: bool,
    toolbar: Html,
    table: Html,
    pagination: Html,
    composer: Html,
    aside: Html,
}

pub(crate) struct ChatListPage {
    pages: Pages,
    viewer: Option<Scope>,
    state: ListState,
    columns: ListColumns,
    draft_message: String,
    message_error: Option<String>,
    flash: Option<LocalFlash>,
    framed: bool,
}

impl ChatListPage {
    pub(crate) fn new(
        pages: Pages,
        query: &HashMap<String, String>,
        viewer: Option<Scope>,
        framed: bool,
    ) -> Result<Self> {
        let state = ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?;
        Ok(Self {
            pages,
            viewer,
            state,
            columns: chat_columns()?,
            draft_message: String::new(),
            message_error: None,
            flash: None,
            framed,
        })
    }

    pub(crate) async fn view(&self, db: &mut Db, scope: &Scope) -> Result<String> {
        let (display, tenant_ai_enabled) = {
            let client = db.get().await?;
            let display = self.pages.display(&**client, scope).await?;
            let tenant_ai_enabled =
                tenant_switch::is_enabled(&**client, &self.pages.settings, scope.tenant()).await?;
            (display, tenant_ai_enabled)
        };
        let page = self.state.page;
        let page_size = self.state.page_size;
        let offset =
            i64::try_from(page.saturating_sub(1).saturating_mul(page_size)).unwrap_or(i64::MAX);
        let limit = i64::try_from(page_size).unwrap_or(25);
        let (items, total) = match self
            .pages
            .access
            .list_conversations(db, scope, &self.state.search, limit, offset)
            .await
        {
            Ok(pair) => pair,
            Err(OAuthError::AccessDenied) => {
                return ChatListView {
                    flash: flash_map(self.flash),
                    subtitle: CHAT_DESCRIPTION.into(),
                    header_actions: Html::EMPTY,
                    tenant_ai_enabled,
                    unavailable: true,
                    toolbar: Html::EMPTY,
                    table: Html::EMPTY,
                    pagination: Html::EMPTY,
                    composer: Html::EMPTY,
                    aside: Html::EMPTY,
                }
                .render()
                .map_err(|_| Error::Internal);
            }
            Err(OAuthError::Other(e)) => return Err(e),
            Err(_) => return Err(Error::Forbidden),
        };
        let listening_handles: HashMap<String, bool> = if tenant_ai_enabled {
            self.pages
                .access
                .addressable_chat_apps(db, scope)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|app| (app.handle, app.listening))
                .collect()
        } else {
            HashMap::new()
        };
        let rows = items
            .into_iter()
            .map(|item| {
                let href = format!("{CHAT_LIST_PATH}/{}", item.id);
                let title_cell = Html::render(&RecordLink {
                    href: &href,
                    label: &item.title,
                    record_id: &item.id,
                    workspace: self.framed,
                })
                .map_err(|_| Error::Internal)?;
                let app_cell = match (
                    item.last_app_handle.as_deref(),
                    item.last_app_label.as_deref(),
                ) {
                    (Some(h), Some(l)) => Html::text(&format!("@{h} · {l}")),
                    (Some(h), None) => Html::text(&format!("@{h}")),
                    (None, Some(l)) => Html::text(l),
                    (None, None) => Html::text("—"),
                };
                let status_cell = match item.last_status.as_deref() {
                    Some(code) => {
                        let listening = item
                            .last_app_handle
                            .as_ref()
                            .and_then(|handle| listening_handles.get(handle))
                            .copied()
                            .unwrap_or(false);
                        status_badge(code, listening)?
                    }
                    None => Html::text("—"),
                };
                let updated_cell = Html::render(&ChatInstant {
                    instant: instant(
                        &display,
                        format!("chat-conv-{}-updated", item.id),
                        item.updated_at,
                    )?,
                })
                .map_err(|_| Error::Internal)?;
                Ok(FlexRow::new(&item.id)
                    .slot("title", title_cell)
                    .slot("app", app_cell)
                    .slot("messages", Html::text(&item.message_count.to_string()))
                    .slot("status", status_cell)
                    .slot("updated", updated_cell))
            })
            .collect::<Result<Vec<_>>>()?;
        let empty = if self.state.search.is_empty() {
            TableEmpty::State(EmptyState::missing(
                "No conversations yet",
                "Write the first message with @handle.",
            ))
        } else {
            TableEmpty::State(EmptyState::missing(
                "No matching conversations",
                "Try a different search term.",
            ))
        };
        let counts = PageCounts::new(page, page_size, u64::try_from(total).unwrap_or(0));
        let columns = self.columns.flex_columns();
        let mut flex = FlexTable::new("ai-chat-table", columns, rows).counts(counts);
        flex.zoom = self.columns.zoom;
        flex.suggestions = self.columns.flex_suggestions();
        flex.add_query = &self.columns.add_query;
        flex.empty = Some(empty);
        let table = Html::render(&flex).map_err(|_| Error::Internal)?;
        let toolbar = Html::render(&FilterToolbar::new(
            "ai-chat-toolbar",
            vec![ToolbarControl::search(
                "ai-chat-search",
                "search",
                "Search conversations",
                &self.state.search,
                "Search conversations",
            )],
        ))
        .map_err(|_| Error::Internal)?;
        let pagination = Html::render(&Pagination::new("ai-chat-pagination", counts, &PAGE_SIZES))
            .map_err(|_| Error::Internal)?;
        let composer = if tenant_ai_enabled {
            let apps = self
                .pages
                .access
                .addressable_chat_apps(db, scope)
                .await
                .unwrap_or_default();
            let mut message_field = Field::named("message")
                .id("chat-list-message")
                .kind(InputKind::Textarea)
                .label("Message")
                .hint("The conversation name comes from this message.")
                .value(&self.draft_message)
                .placeholder("@app-handle What do you need?");
            if let Some(err) = &self.message_error {
                message_field = message_field.error(err);
            }
            let send_actions = Html::render(&SendActions).map_err(|_| Error::Internal)?;
            let no_apps_link = Html::render(&ActionLink {
                id: "chat-list-no-apps-link",
                icon: "",
                title: "Open AI Connect",
                href: "/settings/ai-connections",
                method: "",
                body: Html::text("AI Connect"),
            })
            .map_err(|_| Error::Internal)?;
            let no_apps_empty = Html::render(
                &EmptyState::missing(
                    "No AI bots switched on",
                    "Switch one on in AI Connect, then write the first message with @handle.",
                )
                .id("chat-list-no-apps")
                .action(no_apps_link),
            )
            .map_err(|_| Error::Internal)?;
            let choices = apps
                .into_iter()
                .map(|app| MentionChoice {
                    handle: app.handle,
                    label: app.label,
                })
                .collect();
            Html::render(&MentionInput {
                id: "chat-list-composer".into(),
                form_id: "chat-list-start-form".into(),
                event: "start_conversation".into(),
                chips_label: "Switched on:".into(),
                choices,
                empty_choices: no_apps_empty,
                menu_label: "Switched-on AI bots".into(),
                field: message_field,
                actions: send_actions,
            })
            .map_err(|_| Error::Internal)?
        } else {
            Html::EMPTY
        };
        ChatListView {
            flash: flash_map(self.flash),
            subtitle: CHAT_DESCRIPTION.into(),
            header_actions: Html::EMPTY,
            tenant_ai_enabled,
            unavailable: false,
            toolbar,
            table,
            pagination,
            composer,
            aside: crate::chat_panels::aside(&self.pages, db, scope, Html::EMPTY).await?,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

impl LiveState<Scope, Error> for ChatListPage {
    fn subscriptions(&mut self) -> Vec<Subscription> {
        let _ = &self.viewer;
        vec![
            self.pages.access.subscribe_chat(),
            self.pages.access.subscribe_connections(),
            self.pages.reviews.watch_pages(),
            bilibi_tiling::subscribe(),
        ]
    }

    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut redirect = None;
            let mut events = Vec::new();
            match request.input {
                LiveInput::Params(params) => {
                    self.state =
                        ListState::parse(params, SPEC.clone()).map_err(|_| Error::Internal)?;
                }
                LiveInput::Event(payload) => match payload
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                {
                    "clear-flash" | "dismiss_flash" => {
                        self.flash = None;
                    }
                    "filters" => {
                        let values = params::form_values_checked(payload, FILTERS_FORM, 255)
                            .map_err(Error::refused)?;
                        self.state.apply_filters(&values);
                    }
                    "page" => {
                        let values =
                            params::string_values_checked(payload, 32).map_err(Error::refused)?;
                        self.state.put_page(values.get("page").map(String::as_str));
                    }
                    "app-frame" => {
                        events = crate::chat_panels::review_bridge(
                            &self.pages,
                            request.db,
                            request.scope,
                            payload,
                        )
                        .await?
                        .events;
                    }
                    "grid" => {
                        let values =
                            params::string_values_checked(payload, 255).map_err(Error::refused)?;
                        self.columns.handle(&values);
                    }
                    "start_conversation" => {
                        let values = params::string_values_checked(payload, 4_200)
                            .map_err(Error::refused)?;
                        let text = values.get("message").map(String::as_str).unwrap_or("");
                        self.draft_message = text.to_owned();
                        self.message_error = None;
                        match self
                            .pages
                            .access
                            .start_conversation(request.db, request.scope, text)
                            .await
                        {
                            Ok(id) => {
                                self.draft_message.clear();
                                redirect = Some(format!("{CHAT_LIST_PATH}/{id}"));
                            }
                            Err(ChatError::Invalid { message, .. }) => {
                                self.message_error = Some(message);
                            }
                            Err(ChatError::Refusal(refusal)) => {
                                self.message_error = Some(refusal.message);
                            }
                            Err(ChatError::Forbidden) => {
                                self.flash = Some(LocalFlash {
                                    kind: StatusKind::Error,
                                    message:
                                        "You cannot start AI chat conversations from this session.",
                                });
                            }
                            Err(_) => {
                                self.message_error =
                                    Some("Could not start the conversation.".into());
                            }
                        }
                    }
                    _ => {}
                },
                LiveInput::Refresh => {}
            }
            let html = self.view(request.db, request.scope).await?;
            Ok(LiveBody {
                html,
                query: self.state.to_params(),
                redirect,
                events,
                ..LiveBody::default()
            })
        })
    }
}

#[derive(Template)]
#[template(path = "chat_detail.html")]
struct ChatDetailView {
    flash: FlashMap<'static>,
    title: String,
    back: Html,
    header_actions: Html,
    tenant_ai_enabled: bool,
    unavailable: bool,
    can_send: bool,
    thread: Html,
    composer: Html,
    aside: Html,
}

pub(crate) struct ChatDetailPage {
    pages: Pages,
    viewer: Option<Scope>,
    conversation_id: String,
    before_seq: Option<i64>,
    draft_message: String,
    message_error: Option<String>,
    flash: Option<LocalFlash>,
    presence: Arc<PresenceExpiry>,
}

/// The next moment the composer's presence changes by itself: the earliest
/// listening window closing, as epoch milliseconds (`0` when nothing is
/// listening). Every render records it and one subscription wakes the page at
/// that moment, so **Listening** cannot outlive its window on an open page.
#[derive(Default)]
struct PresenceExpiry {
    deadline_ms: AtomicU64,
    changed: tokio::sync::Notify,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

impl PresenceExpiry {
    fn record(&self, apps: &[crate::chat::AddressableApp]) {
        let deadline = apps
            .iter()
            .filter(|app| app.listening)
            .filter_map(|app| app.heard_at)
            .filter_map(|at| at.checked_add(crate::chat::CHAT_LISTENING))
            .filter_map(|at| at.duration_since(UNIX_EPOCH).ok())
            .map(|since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
            .min()
            .unwrap_or(0);
        self.deadline_ms.store(deadline, Ordering::Relaxed);
        self.changed.notify_one();
    }

    fn subscribe(self: &Arc<Self>, scope: &Scope) -> Subscription {
        let (sender, receiver) = tokio::sync::broadcast::channel(1);
        let expiry = self.clone();
        let (tenant, user) = (scope.tenant(), scope.user());
        tokio::spawn(async move {
            loop {
                let at = expiry.deadline_ms.load(Ordering::Relaxed);
                if at == 0 {
                    tokio::select! {
                        _ = expiry.changed.notified() => {}
                        _ = sender.closed() => break,
                    }
                    continue;
                }
                let now = now_ms();
                if at > now {
                    let wait = Duration::from_millis(at - now) + Duration::from_millis(200);
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = expiry.changed.notified() => {}
                        _ = sender.closed() => break,
                    }
                    continue;
                }
                let change = bilibi_ui::page::Change {
                    tenant,
                    user: Some(user),
                };
                if sender.send(change).is_err() {
                    break;
                }
                // The next render records the new deadline; pause so a slow
                // render cannot turn this into a wake loop.
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        });
        Subscription { receiver }
    }
}

fn parse_before_seq(query: &HashMap<String, String>) -> Option<i64> {
    query
        .get("before")
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|&seq| seq > 0)
}

impl ChatDetailPage {
    pub(crate) fn new(
        pages: Pages,
        path: &HashMap<String, String>,
        query: &HashMap<String, String>,
        viewer: Option<Scope>,
    ) -> Result<Self> {
        let id = path.get("id").cloned().unwrap_or_default();
        if !bilibi_agent_api::valid_chat_id(&id) {
            return Err(Error::NotFound);
        }
        Ok(Self {
            pages,
            viewer,
            conversation_id: id,
            before_seq: parse_before_seq(query),
            draft_message: String::new(),
            message_error: None,
            flash: None,
            presence: Arc::new(PresenceExpiry::default()),
        })
    }

    pub(crate) async fn view(&self, db: &mut Db, scope: &Scope) -> Result<String> {
        let back = Html::render(&BackLink {
            href: CHAT_LIST_PATH,
            title: "AI Chat",
            ..BackLink::default()
        })
        .map_err(|_| Error::Internal)?;
        let (display, tenant_ai_enabled) = {
            let client = db.get().await?;
            let display = self.pages.display(&**client, scope).await?;
            let tenant_ai_enabled =
                tenant_switch::is_enabled(&**client, &self.pages.settings, scope.tenant()).await?;
            (display, tenant_ai_enabled)
        };
        let (detail, raw_messages, has_older) = match self
            .pages
            .access
            .get_conversation(db, scope, &self.conversation_id, self.before_seq)
            .await
        {
            Ok(tuple) => tuple,
            Err(OAuthError::AccessDenied) => {
                return ChatDetailView {
                    flash: flash_map(self.flash),
                    title: "AI Chat".into(),
                    back,
                    header_actions: Html::EMPTY,
                    tenant_ai_enabled,
                    unavailable: true,
                    can_send: false,
                    thread: Html::EMPTY,
                    composer: Html::EMPTY,
                    aside: Html::EMPTY,
                }
                .render()
                .map_err(|_| Error::Internal);
            }
            Err(OAuthError::NotFound) => return Err(Error::NotFound),
            Err(OAuthError::Other(e)) => return Err(e),
            Err(_) => return Err(Error::Forbidden),
        };
        let can_send = tenant_ai_enabled;
        let apps = if can_send {
            self.pages
                .access
                .addressable_chat_apps(db, scope)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        self.presence.record(&apps);
        let listening: HashMap<i64, bool> = apps
            .iter()
            .map(|app| (app.connection_id, app.listening))
            .collect();
        let oldest_seq = raw_messages.first().map(|m| m.seq);
        let messages = raw_messages
            .into_iter()
            .map(|msg| {
                let from_staff = msg.direction == "staff";
                let badge = if from_staff {
                    status_badge(
                        &msg.status,
                        listening.get(&msg.connection_id).copied().unwrap_or(false),
                    )?
                } else {
                    Html::EMPTY
                };
                let when = Html::render(&ChatInstant {
                    instant: instant(&display, format!("chat-msg-{}-at", msg.id), msg.created_at)?,
                })
                .map_err(|_| Error::Internal)?;
                let (author, author_meta) = if from_staff {
                    ("You".into(), format!("to @{}", msg.app_handle))
                } else {
                    (
                        format!("@{}", msg.app_handle),
                        format!("· {}", msg.app_label),
                    )
                };
                Ok(ThreadMessage {
                    id: msg.id,
                    author,
                    author_meta,
                    status_badge: badge,
                    when,
                    body: msg.body,
                    failure_reason: msg.failure_reason,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let earlier_href = has_older
            .then_some(oldest_seq)
            .flatten()
            .map(|seq| format!("{CHAT_LIST_PATH}/{}?before={seq}", self.conversation_id));
        let latest_href = self
            .before_seq
            .map(|_| format!("{CHAT_LIST_PATH}/{}", self.conversation_id));
        let header_actions = Html::render(&Button {
            id: "chat-ai-connect-link",
            href: "/settings/ai-connections",
            body: Html::text("AI Connect"),
            variant: ButtonVariant::Secondary,
            ..Button::default()
        })
        .map_err(|_| Error::Internal)?;
        let help_text = match detail.default_app {
            Some(app) => format!("Messages with no @ go to @{} (last replied).", app.handle),
            None => "Type @ to pick one of your switched-on AI bots.".into(),
        };
        let mut message_field = Field::named("message")
            .id("chat-message-input")
            .kind(InputKind::Textarea)
            .label("Message")
            .hint(&help_text)
            .value(&self.draft_message)
            .placeholder("@app-handle What do you need?");
        if let Some(err) = &self.message_error {
            message_field = message_field.error(err);
        }
        let send_actions = Html::render(&SendActions).map_err(|_| Error::Internal)?;
        let thread_empty = Html::render(
            &EmptyState::missing(
                "No messages yet",
                "Address one of your switched-on AI bots below with @handle.",
            )
            .id("chat-thread-empty"),
        )
        .map_err(|_| Error::Internal)?;
        let thread = Html::render(&MessageThread {
            id: "chat-messages".into(),
            messages,
            empty: thread_empty,
            earlier_href,
            latest_href,
        })
        .map_err(|_| Error::Internal)?;
        let composer = if can_send {
            let no_apps_link = Html::render(&ActionLink {
                id: "chat-no-apps-link",
                icon: "",
                title: "Open AI Connect",
                href: "/settings/ai-connections",
                method: "",
                body: Html::text("AI Connect"),
            })
            .map_err(|_| Error::Internal)?;
            let no_apps_empty = Html::render(
                &EmptyState::missing(
                    "No AI bots switched on",
                    "Switch one on in AI Connect before sending a message.",
                )
                .id("chat-no-apps")
                .action(no_apps_link),
            )
            .map_err(|_| Error::Internal)?;
            let mut lines = Vec::new();
            for app in &apps {
                // TODO(copy): Listening and Not listening.
                let state = if app.listening {
                    "Listening"
                } else {
                    "Not listening"
                };
                let mut line = Html::text(&format!("@{} · {state}", app.handle));
                if let Some(at) = app.heard_at {
                    line.push(&Html::text(" · "));
                    let when = instant(&display, format!("chat-heard-{}", app.connection_id), at)?;
                    line.push(
                        &Html::render(&ChatInstant { instant: when })
                            .map_err(|_| Error::Internal)?,
                    );
                }
                lines.push(line);
            }
            let presence = if lines.is_empty() {
                Html::EMPTY
            } else {
                Html::render(&AppPresence { lines }).map_err(|_| Error::Internal)?
            };
            let choices = apps
                .into_iter()
                .map(|app| MentionChoice {
                    handle: app.handle,
                    label: app.label,
                })
                .collect();
            let mut composer = presence;
            composer.push(
                &Html::render(&MentionInput {
                    id: "chat-composer".into(),
                    form_id: "chat-send-form".into(),
                    event: "send_chat_message".into(),
                    chips_label: "Switched on:".into(),
                    choices,
                    empty_choices: no_apps_empty,
                    menu_label: "Switched-on AI bots".into(),
                    field: message_field,
                    actions: send_actions,
                })
                .map_err(|_| Error::Internal)?,
            );
            composer
        } else {
            Html::EMPTY
        };
        ChatDetailView {
            flash: flash_map(self.flash),
            title: detail.title,
            back,
            header_actions,
            tenant_ai_enabled,
            unavailable: false,
            can_send,
            thread,
            composer,
            aside: crate::chat_panels::aside(&self.pages, db, scope, Html::EMPTY).await?,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

impl LiveState<Scope, Error> for ChatDetailPage {
    fn subscriptions(&mut self) -> Vec<Subscription> {
        let mut subs = vec![
            self.pages.access.subscribe_chat(),
            self.pages.access.subscribe_connections(),
            self.pages.reviews.watch_pages(),
            bilibi_tiling::subscribe(),
        ];
        if let Some(viewer) = &self.viewer {
            subs.push(self.pages.access.subscribe_liveness(viewer));
            subs.push(self.presence.subscribe(viewer));
        }
        subs
    }

    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut events = Vec::new();
            match request.input {
                LiveInput::Params(params) => {
                    self.before_seq = parse_before_seq(params);
                }
                LiveInput::Event(payload) => match payload
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                {
                    "clear-flash" | "dismiss_flash" => {
                        self.flash = None;
                    }
                    "send_chat_message" => {
                        let values = params::string_values_checked(payload, 4_200)
                            .map_err(Error::refused)?;
                        let text = values.get("message").map(String::as_str).unwrap_or("");
                        self.draft_message = text.to_owned();
                        self.message_error = None;
                        match self
                            .pages
                            .access
                            .send_chat_message(
                                request.db,
                                request.scope,
                                &self.conversation_id,
                                text,
                            )
                            .await
                        {
                            Ok(_) => {
                                self.before_seq = None;
                                self.draft_message.clear();
                                self.message_error = None;
                            }
                            Err(ChatError::Invalid { message, .. }) => {
                                self.message_error = Some(message);
                            }
                            Err(ChatError::Refusal(refusal)) => {
                                self.message_error = Some(refusal.message);
                            }
                            Err(ChatError::Forbidden) => {
                                self.flash = Some(LocalFlash {
                                    kind: StatusKind::Error,
                                    message: "You cannot send AI chat messages from this session.",
                                });
                            }
                            Err(ChatError::NotFound) => return Err(Error::NotFound),
                            Err(_) => {
                                self.message_error = Some("Could not send message.".into());
                            }
                        }
                    }
                    "app-frame" => {
                        events = crate::chat_panels::review_bridge(
                            &self.pages,
                            request.db,
                            request.scope,
                            payload,
                        )
                        .await?
                        .events;
                    }
                    _ => {}
                },
                _ => {}
            }
            let html = self.view(request.db, request.scope).await?;
            Ok(LiveBody {
                html,
                events,
                ..LiveBody::default()
            })
        })
    }
}

fn status_badge(code: &str, listening: bool) -> Result<Html> {
    let (kind, label) = match code {
        // TODO(copy): "Not listening" when a queued message has no recent chat_next.
        "queued" if !listening => (BadgeKind::Warning, "Not listening"),
        "queued" => (BadgeKind::Neutral, "Queued"),
        "delivered" => (BadgeKind::Warning, "Delivered"),
        "read" => (BadgeKind::Plain, "Read"),
        "replied" => (BadgeKind::Success, "Replied"),
        "not_delivered" => (BadgeKind::Danger, "Not delivered"),
        _ => (BadgeKind::Neutral, code),
    };
    Html::render(&Badge::status(kind, label)).map_err(|_| Error::Internal)
}

#[derive(Template)]
#[template(
    source = r#"<ul id="chat-app-presence" class="mb-2 space-y-1 text-sm text-ink-muted">{% for line in lines %}<li>{{ line }}</li>{% endfor %}</ul>"#,
    ext = "html"
)]
struct AppPresence {
    lines: Vec<Html>,
}
