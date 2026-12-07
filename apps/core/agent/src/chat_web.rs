//! Staff-facing AI Chat pages: `/ai/chat` (FlexTable conversation list on
//! `ListState`) and `/ai/chat/{id}` (live conversation thread + `@handle`
//! composer).
use crate::{
    chat::THREAD_PAGE_SIZE,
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
    CreateButton, EmptyState, Field, FilterToolbar, FlashMap, FlexRow, FlexTable, Html, InputKind,
    ListColumns, ListSpec, ListState, MentionChoice, MentionInput, MessageThread, PageCounts,
    Pagination, StatusKind, TableEmpty, ThreadMessage, ToolbarControl, NO_FLASH,
};
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

pub(crate) const CHAT_LIST_PATH: &str = "/ai/chat";
pub(crate) const CHAT_DESCRIPTION: &str = "Talk with your own connected AI apps.";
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
            BuiltinColumn::new("app", "Last AI app"),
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
    source = r#"{% import "components.html" as ui %}{% call ui::button(id="new-chat-cancel", event="cancel_create", variant=bilibi_ui::ButtonVariant::Secondary) %}Cancel{% endcall %}{% call ui::button(id="new-chat-submit", button_type="submit", variant=bilibi_ui::ButtonVariant::Primary, working="Creating…") %}Start conversation{% endcall %}"#,
    ext = "html"
)]
struct CreateActions;

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::button(id="chat-send-btn", button_type="submit", variant=bilibi_ui::ButtonVariant::Primary, working="Sending…") %}Send{% endcall %}"#,
    ext = "html"
)]
struct SendActions;

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::cluster(parts=parts) %}{% endcall %}"#,
    ext = "html"
)]
struct ThreadPager {
    parts: Vec<Html>,
}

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
    creating: bool,
    title_field: Field,
    create_actions: Html,
}

pub(crate) struct ChatListPage {
    pages: Pages,
    viewer: Option<Scope>,
    state: ListState,
    columns: ListColumns,
    creating: bool,
    draft_title: String,
    title_error: Option<String>,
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
            creating: false,
            draft_title: String::new(),
            title_error: None,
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
                let title_field = Field::named("title").id("new-chat-title").label("Title");
                return ChatListView {
                    flash: flash_map(self.flash),
                    subtitle: CHAT_DESCRIPTION.into(),
                    header_actions: Html::EMPTY,
                    tenant_ai_enabled,
                    unavailable: true,
                    toolbar: Html::EMPTY,
                    table: Html::EMPTY,
                    pagination: Html::EMPTY,
                    creating: false,
                    title_field,
                    create_actions: Html::EMPTY,
                }
                .render()
                .map_err(|_| Error::Internal);
            }
            Err(OAuthError::Other(e)) => return Err(e),
            Err(_) => return Err(Error::Forbidden),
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
                    Some(code) => status_badge(code)?,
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
                "Start a conversation to talk with your own switched-on AI apps.",
            ))
        } else {
            TableEmpty::State(EmptyState::missing(
                "No matching conversations",
                "Try a different search term.",
            ))
        };
        let columns = self.columns.flex_columns();
        let mut flex = FlexTable::new("ai-chat-table", columns, rows);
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
        let counts = PageCounts::new(page, page_size, u64::try_from(total).unwrap_or(0));
        let pagination = Html::render(&Pagination::new("ai-chat-pagination", counts, &PAGE_SIZES))
            .map_err(|_| Error::Internal)?;
        let header_actions = Html::render(&CreateButton {
            id: "new-chat-button",
            noun: "Conversation",
            event: "open_create",
            ..CreateButton::default()
        })
        .map_err(|_| Error::Internal)?;
        let mut title_field = Field::named("title")
            .id("new-chat-title")
            .label("Title")
            .value(&self.draft_title)
            .required()
            .placeholder("Import companies from CSV");
        if let Some(err) = &self.title_error {
            title_field = title_field.error(err);
        }
        let create_actions = Html::render(&CreateActions).map_err(|_| Error::Internal)?;
        ChatListView {
            flash: flash_map(self.flash),
            subtitle: CHAT_DESCRIPTION.into(),
            header_actions,
            tenant_ai_enabled,
            unavailable: false,
            toolbar,
            table,
            pagination,
            creating: self.creating,
            title_field,
            create_actions,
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
        ]
    }

    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut redirect = None;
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
                    "grid" => {
                        let values =
                            params::string_values_checked(payload, 255).map_err(Error::refused)?;
                        self.columns.handle(&values);
                    }
                    "open_create" => {
                        self.creating = true;
                        self.draft_title.clear();
                        self.title_error = None;
                    }
                    "cancel_create" => {
                        self.creating = false;
                        self.title_error = None;
                    }
                    "create_conversation" => {
                        let values =
                            params::string_values_checked(payload, 255).map_err(Error::refused)?;
                        let title = values.get("title").map(String::as_str).unwrap_or("").trim();
                        self.draft_title = title.to_owned();
                        if title.is_empty() || title.chars().count() > 200 {
                            self.title_error = Some("Title must be 1 to 200 characters.".into());
                        } else {
                            match self
                                .pages
                                .access
                                .create_conversation(request.db, request.scope, title)
                                .await
                            {
                                Ok(id) => {
                                    self.creating = false;
                                    self.draft_title.clear();
                                    self.title_error = None;
                                    redirect = Some(format!("{CHAT_LIST_PATH}/{id}"));
                                }
                                Err(OAuthError::AccessDenied) => {
                                    self.creating = false;
                                    self.flash = Some(LocalFlash {
                                        kind: StatusKind::Error,
                                        message: "You cannot start AI chat conversations while viewing as someone else.",
                                    });
                                }
                                Err(_) => {
                                    self.title_error =
                                        Some("Could not create conversation.".into());
                                }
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
}

pub(crate) struct ChatDetailPage {
    pages: Pages,
    viewer: Option<Scope>,
    conversation_id: String,
    before_seq: Option<i64>,
    draft_message: String,
    message_error: Option<String>,
    flash: Option<LocalFlash>,
}

impl ChatDetailPage {
    pub(crate) fn new(
        pages: Pages,
        path: &HashMap<String, String>,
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
            before_seq: None,
            draft_message: String::new(),
            message_error: None,
            flash: None,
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
            .get_conversation(
                db,
                scope,
                &self.conversation_id,
                self.before_seq,
                THREAD_PAGE_SIZE,
            )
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
        let handles_json = serde_json::to_string(
            &apps
                .iter()
                .map(|app| json!({"handle": app.handle, "label": app.label}))
                .collect::<Vec<_>>(),
        )
        .unwrap_or_else(|_| "[]".into());
        let oldest_seq = raw_messages.first().map(|m| m.seq);
        let messages = raw_messages
            .into_iter()
            .map(|msg| {
                let from_staff = msg.direction == "staff";
                let badge = if from_staff {
                    status_badge(&msg.status)?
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
        let mut pager_parts = Vec::new();
        if let Some(seq) = has_older.then_some(oldest_seq).flatten() {
            let seq_str = seq.to_string();
            pager_parts.push(
                Html::render(&Button {
                    id: "chat-load-earlier",
                    button_type: "button",
                    event: "load_earlier",
                    data_key: &seq_str,
                    variant: ButtonVariant::Secondary,
                    body: Html::text("Earlier messages"),
                    ..Button::default()
                })
                .map_err(|_| Error::Internal)?,
            );
        }
        if self.before_seq.is_some() {
            pager_parts.push(
                Html::render(&Button {
                    id: "chat-load-latest",
                    button_type: "button",
                    event: "load_latest",
                    variant: ButtonVariant::Secondary,
                    body: Html::text("Latest messages"),
                    ..Button::default()
                })
                .map_err(|_| Error::Internal)?,
            );
        }
        let pager = if !pager_parts.is_empty() {
            Html::render(&ThreadPager { parts: pager_parts }).map_err(|_| Error::Internal)?
        } else {
            Html::EMPTY
        };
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
            None => "Type @ to pick one of your switched-on AI apps.".into(),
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
                "Address one of your switched-on AI apps below with @handle.",
            )
            .id("chat-thread-empty"),
        )
        .map_err(|_| Error::Internal)?;
        let thread = Html::render(&MessageThread {
            id: "chat-messages".into(),
            messages,
            empty: thread_empty,
            pager,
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
                    "No AI apps switched on",
                    "Switch one on in AI Connect before sending a message.",
                )
                .id("chat-no-apps")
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
                id: "chat-composer".into(),
                form_id: "chat-send-form".into(),
                event: "send_chat_message".into(),
                handles_json,
                chips_label: "Switched on:".into(),
                choices,
                empty_choices: no_apps_empty,
                menu_label: "Switched-on AI apps".into(),
                field: message_field,
                actions: send_actions,
            })
            .map_err(|_| Error::Internal)?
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
        ];
        if let Some(viewer) = &self.viewer {
            subs.push(self.pages.access.subscribe_liveness(viewer));
        }
        subs
    }

    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(payload) = request.input {
                match payload
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                {
                    "clear-flash" | "dismiss_flash" => {
                        self.flash = None;
                    }
                    "load_earlier" => {
                        let key = payload
                            .get("key")
                            .and_then(serde_json::Value::as_str)
                            .and_then(|s| s.parse::<i64>().ok());
                        if let Some(seq) = key.filter(|&s| s > 0) {
                            self.before_seq = Some(seq);
                        }
                    }
                    "load_latest" => {
                        self.before_seq = None;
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
                    _ => {}
                }
            }
            let html = self.view(request.db, request.scope).await?;
            Ok(LiveBody {
                html,
                ..LiveBody::default()
            })
        })
    }
}

fn status_badge(code: &str) -> Result<Html> {
    let (kind, label) = match code {
        "queued" => (BadgeKind::Neutral, "Queued"),
        "delivered" => (BadgeKind::Warning, "Delivered"),
        "read" => (BadgeKind::Plain, "Read"),
        "replied" => (BadgeKind::Success, "Replied"),
        "not_delivered" => (BadgeKind::Danger, "Not delivered"),
        _ => (BadgeKind::Neutral, code),
    };
    Html::render(&Badge::status(kind, label)).map_err(|_| Error::Internal)
}
