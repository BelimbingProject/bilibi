//! Staff-facing AI Chat pages: `/ai/chat` (one continuous thread per user in a
//! tenant) and `/ai/chat/{id}` (direct link to a specific thread).
use crate::{
    chat::Outgoing,
    chat_about,
    chat_panels::PresenceExpiry,
    tenant_switch,
    web::{instant, Instant, Pages},
    OAuthError,
};
use askama::Template;
use bilibi_agent_api::ChatError;
use bilibi_database::{Db, Error, Result};
use bilibi_records::Reference;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, Subscription},
    params, Badge, BadgeKind, Button, ButtonVariant, EmptyState, Field, FlashMap, Html, InputKind,
    MentionChoice, MentionInput, MessageThread, ReplyNotifier, StatusKind, ThreadMessage, NO_FLASH,
};
use std::{collections::HashMap, sync::Arc};

pub(crate) const CHAT_LIST_PATH: &str = "/ai/chat";

#[derive(Clone, Copy)]
pub(crate) struct LocalFlash {
    pub(crate) kind: StatusKind,
    pub(crate) message: &'static str,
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
    source = r#"{% import "components.html" as ui %}{% call ui::button(id="chat-send-btn", button_type="submit", variant=bilibi_ui::ButtonVariant::Primary, working="Sending…") %}Send{% endcall %}"#,
    ext = "html"
)]
struct SendActions;

#[derive(Template)]
#[template(
    source = r#"<a id="{{ id }}" href="/settings/ai-connections" data-workspace-show="/settings/ai-connections" title="Open AI Connect" class="{{ bilibi_ui::DEMOTED_ACTION_CLASS }}">AI Connect</a>"#,
    ext = "html"
)]
struct AiConnectLink<'a> {
    id: &'a str,
}

#[derive(Template)]
#[template(path = "chat_list.html")]
struct ChatListView {
    saved: Html,
    flash: FlashMap<'static>,
    header_actions: Html,
    tenant_ai_enabled: bool,
    unavailable: bool,
    thread: Html,
    composer: Html,
    aside: Html,
}

pub(crate) struct ChatListPage {
    /// The record the thread is narrowed to.
    about: Option<Reference>,
    editing_schedule: Option<i64>,
    requests: bilibi_ui::ListState,
    deleted_request: Option<serde_json::Value>,
    pages: Pages,
    viewer: Option<Scope>,
    framed: bool,
    /// The record the person left out of the next message.
    left_out: Option<Reference>,
    before_seq: Option<i64>,
    draft_message: String,
    message_error: Option<String>,
    flash: Option<LocalFlash>,
    presence: Arc<PresenceExpiry>,
    uncertain_frame: Option<String>,
}

impl ChatListPage {
    pub(crate) fn new(
        pages: Pages,
        query: &HashMap<String, String>,
        viewer: Option<Scope>,
        framed: bool,
    ) -> Result<Self> {
        Ok(Self {
            about: chat_about::parse(query),
            framed,
            left_out: None,
            editing_schedule: None,
            requests: crate::standing::ui::state(query)?,
            deleted_request: None,
            pages,
            viewer,
            before_seq: parse_before_seq(query),
            draft_message: String::new(),
            message_error: None,
            flash: None,
            presence: Arc::new(PresenceExpiry::default()),
            uncertain_frame: None,
        })
    }

    pub(crate) async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        let (display, tenant_ai_enabled) = {
            let client = db.get().await?;
            let display = self.pages.display(&**client, scope).await?;
            let tenant_ai_enabled =
                tenant_switch::is_enabled(&**client, &self.pages.settings, scope.tenant()).await?;
            (display, tenant_ai_enabled)
        };
        let (items, _total) = match self
            .pages
            .access
            .list_conversations(db, scope, "", 1, 0)
            .await
        {
            Ok(pair) => pair,
            Err(OAuthError::AccessDenied) => {
                return ChatListView {
                    saved: Html::EMPTY,
                    flash: flash_map(self.flash),
                    header_actions: Html::EMPTY,
                    tenant_ai_enabled,
                    unavailable: true,
                    thread: Html::EMPTY,
                    composer: Html::EMPTY,
                    aside: Html::EMPTY,
                }
                .render()
                .map_err(|_| Error::Internal);
            }
            Err(OAuthError::Other(e)) => return Err(e),
            Err(_) => return Err(Error::Forbidden),
        };
        let apps = if tenant_ai_enabled {
            self.pages
                .access
                .addressable_chat_apps(db, scope)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        self.presence.record(&apps);
        let no_bots = apps.is_empty();
        let (mut page, default_app_handle) = match items.into_iter().next() {
            Some(conv) => match self
                .pages
                .access
                .get_conversation(db, scope, &conv.id, self.before_seq)
                .await
            {
                Ok((detail, messages, has_older)) => (
                    Some((messages, has_older)),
                    detail.default_app.map(|app| app.handle),
                ),
                Err(OAuthError::NotFound) => (None, None),
                Err(OAuthError::Other(e)) => return Err(e),
                Err(_) => return Err(Error::Forbidden),
            },
            None => (None, None),
        };
        if let Some(record) = &self.about {
            match self
                .pages
                .access
                .messages_about(db, scope, record, self.before_seq)
                .await
            {
                Ok(Some(narrowed)) => page = Some(narrowed),
                // The record is gone or closed to this person: show them all.
                Ok(None) => self.about = None,
                Err(OAuthError::Other(e)) => return Err(e),
                Err(_) => return Err(Error::Forbidden),
            }
        }
        let shown = page.iter().flat_map(|(messages, _)| messages);
        let records = self
            .pages
            .access
            .chat_records(
                db,
                scope,
                shown
                    .filter_map(|message| message.about.clone())
                    .chain(self.about.clone()),
            )
            .await?;
        let mut thread = match &self.about {
            Some(record) => chat_about::filter_line(records.pill(
                record,
                "chat-filter-record".into(),
                self.framed,
            )?)?,
            None => Html::EMPTY,
        };
        if let Some((messages, has_older)) = page {
            thread.push(&render_thread(
                &display,
                &apps,
                messages,
                ThreadPlace {
                    path: CHAT_LIST_PATH,
                    about: self.about.as_ref(),
                    before_seq: self.before_seq,
                    has_older,
                    records: &records,
                    framed: self.framed,
                },
            )?);
        }
        let composer = if tenant_ai_enabled && !no_bots {
            render_composer(
                &display,
                &apps,
                default_app_handle.as_deref(),
                records.next_line(self.left_out.as_ref(), self.framed)?,
                &self.draft_message,
                self.message_error.as_deref(),
                ComposerIds {
                    id: "chat-list-composer",
                    form_id: "chat-list-start-form",
                    event: "send_chat_message",
                    field_id: "chat-list-message",
                    no_apps_id: "chat-list-no-apps",
                    no_apps_link_id: "chat-list-no-apps-link",
                },
            )?
        } else {
            Html::EMPTY
        };
        let bot_states = if tenant_ai_enabled && no_bots {
            match self.pages.access.bot_states(db, scope).await {
                Ok(states) => Some(states),
                Err(OAuthError::Other(error)) => return Err(error),
                Err(_) => None,
            }
        } else {
            None
        };
        ChatListView {
            saved: crate::standing::ui::saved(
                db,
                scope,
                &display,
                &mut self.requests,
                self.editing_schedule,
                self.deleted_request.is_some(),
            )
            .await?,
            flash: flash_map(self.flash),
            header_actions: Html::EMPTY,
            tenant_ai_enabled,
            unavailable: false,
            thread,
            composer,
            aside: crate::chat_panels::aside(
                &self.pages,
                db,
                scope,
                Html::EMPTY,
                bot_states.as_ref(),
                self.uncertain_frame.as_deref(),
            )
            .await?,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

impl LiveState<Scope, Error> for ChatListPage {
    fn subscriptions(&mut self) -> Vec<Subscription> {
        let mut subs = vec![
            self.pages.access.subscribe_chat(),
            self.pages.access.subscribe_connections(),
            self.pages.reviews.watch_pages(),
            bilibi_tiling::subscribe(),
            bilibi_tiling::subscribe_view(),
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
                    self.about = chat_about::parse(params);
                    self.requests = crate::standing::ui::state(params)?;
                }
                LiveInput::Event(payload) => match payload
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                {
                    "clear-flash" | "dismiss_flash" => {
                        self.flash = None;
                    }
                    "leave_out_record" => {
                        self.left_out = self.pages.access.viewed_record(request.scope);
                    }
                    "include_record" => self.left_out = None,
                    "edit_schedule" => {
                        self.editing_schedule = params::positive_id(payload["id"].as_str())
                    }
                    "cancel_schedule" => self.editing_schedule = None,
                    "requests_page" => self.requests.put_page(payload["page"].as_str()),
                    "requests_size" => self.requests.apply_filters(
                        &params::form_values_checked(
                            payload,
                            bilibi_ui::list_state::FILTERS_FORM,
                            params::FIELD_LIMIT,
                        )
                        .map_err(Error::refused)?,
                    ),
                    "update_schedule" | "pause_request" | "delete_request" | "undo_delete" => {
                        let outcome = if payload["type"] == "undo_delete" {
                            let input = self.deleted_request.clone().ok_or(Error::Invalid)?;
                            crate::standing::ui::restore(
                                request.db,
                                request.scope,
                                request.credential,
                                input,
                            )
                            .await
                            .map(|()| {
                                self.deleted_request = None;
                                Some("Request restored.")
                            })
                        } else {
                            crate::standing::ui::change(
                                request.db,
                                request.scope,
                                request.credential,
                                payload,
                            )
                            .await
                            .map(|deleted| match deleted {
                                Some(input) => {
                                    self.deleted_request = Some(input);
                                    None
                                }
                                None => Some("Request updated."),
                            })
                        };
                        self.flash = match outcome {
                            Ok(message) => {
                                self.editing_schedule = None;
                                message.map(|message| LocalFlash {
                                    kind: StatusKind::Success,
                                    message,
                                })
                            }
                            Err(Error::Forbidden) => {
                                return Err(Error::refused(bilibi_ui::forbidden(
                                    "change saved requests",
                                )))
                            }
                            Err(Error::Invalid) if payload["type"] == "update_schedule" => {
                                return Err(Error::refused(
                                    "Check the repeat interval, local time and time zone.",
                                ));
                            }
                            Err(Error::Conflict | Error::NotFound) => {
                                return Err(Error::refused(
                                    "The request changed. Reload and try again.",
                                ))
                            }
                            Err(Error::Invalid) => Some(LocalFlash {
                                kind: StatusKind::Error,
                                message: "Check your connection in AI Connect.",
                            }),
                            Err(error) => return Err(error),
                        };
                    }
                    "switch_on" => {
                        self.flash = Some(
                            crate::chat_panels::turn_on(
                                &self.pages,
                                request.db,
                                request.scope,
                                payload,
                            )
                            .await?,
                        );
                    }
                    "app-frame" => {
                        events = crate::chat_panels::review_bridge(
                            &mut self.uncertain_frame,
                            &self.pages,
                            request.db,
                            request.scope,
                            payload,
                        )
                        .await?
                        .events;
                    }
                    "send_chat_message" | "start_conversation" => {
                        let values = params::string_values_checked(payload, 4_200)
                            .map_err(Error::refused)?;
                        let raw_text = values.get("message").map(String::as_str).unwrap_or("");
                        self.draft_message = raw_text.to_owned();
                        self.message_error = None;
                        let routed = auto_address_single_app(
                            &self.pages,
                            request.db,
                            request.scope,
                            raw_text,
                        )
                        .await;
                        let existing_id = self
                            .pages
                            .access
                            .list_conversations(request.db, request.scope, "", 1, 0)
                            .await
                            .ok()
                            .and_then(|(items, _)| items.into_iter().next())
                            .map(|item| item.id);
                        let message = Outgoing {
                            body: &routed,
                            with_page: carries_page(&self.pages, request.scope, &mut self.left_out),
                        };
                        let outcome = if let Some(conv_id) = existing_id {
                            self.pages
                                .access
                                .send_chat_message(request.db, request.scope, &conv_id, message)
                                .await
                                .map(|sent| sent.about)
                        } else {
                            self.pages
                                .access
                                .start_conversation(request.db, request.scope, message)
                                .await
                                .map(|_| None)
                        };
                        match outcome {
                            Ok(about) => {
                                // Stay narrowed only while the message shows there.
                                if self.about != about {
                                    self.about = None;
                                }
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
                            Err(_) => {
                                self.message_error = Some("Could not send message.".into());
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
                query: {
                    let mut params = self.requests.to_params();
                    params.extend(chat_about::query(self.about.as_ref(), self.before_seq));
                    params
                },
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
    framed: bool,
    /// The record the person left out of the next message.
    left_out: Option<Reference>,
    before_seq: Option<i64>,
    draft_message: String,
    message_error: Option<String>,
    flash: Option<LocalFlash>,
    presence: Arc<PresenceExpiry>,
    uncertain_frame: Option<String>,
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
        framed: bool,
    ) -> Result<Self> {
        let id = path.get("id").cloned().unwrap_or_default();
        if !bilibi_agent_api::valid_chat_id(&id) {
            return Err(Error::NotFound);
        }
        Ok(Self {
            pages,
            viewer,
            conversation_id: id,
            framed,
            left_out: None,
            before_seq: parse_before_seq(query),
            draft_message: String::new(),
            message_error: None,
            flash: None,
            presence: Arc::new(PresenceExpiry::default()),
            uncertain_frame: None,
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
        let no_bots = apps.is_empty();
        let base_path = format!("{CHAT_LIST_PATH}/{}", self.conversation_id);
        let records = self
            .pages
            .access
            .chat_records(
                db,
                scope,
                raw_messages.iter().filter_map(|m| m.about.clone()),
            )
            .await?;
        let thread = render_thread(
            &display,
            &apps,
            raw_messages,
            ThreadPlace {
                path: &base_path,
                about: None,
                before_seq: self.before_seq,
                has_older,
                records: &records,
                framed: self.framed,
            },
        )?;
        let header_actions = Html::render(&Button {
            id: "chat-ai-connect-link",
            href: "/settings/ai-connections",
            body: Html::text("AI Connect"),
            variant: ButtonVariant::Secondary,
            ..Button::default()
        })
        .map_err(|_| Error::Internal)?;
        let composer = if can_send && !no_bots {
            render_composer(
                &display,
                &apps,
                detail.default_app.as_ref().map(|app| app.handle.as_str()),
                records.next_line(self.left_out.as_ref(), self.framed)?,
                &self.draft_message,
                self.message_error.as_deref(),
                ComposerIds {
                    id: "chat-composer",
                    form_id: "chat-send-form",
                    event: "send_chat_message",
                    field_id: "chat-message-input",
                    no_apps_id: "chat-no-apps",
                    no_apps_link_id: "chat-no-apps-link",
                },
            )?
        } else {
            Html::EMPTY
        };
        let bot_states = if can_send && no_bots {
            match self.pages.access.bot_states(db, scope).await {
                Ok(states) => Some(states),
                Err(OAuthError::Other(error)) => return Err(error),
                Err(_) => None,
            }
        } else {
            None
        };
        ChatDetailView {
            flash: flash_map(self.flash),
            title: "AI Chat".into(),
            header_actions,
            tenant_ai_enabled,
            unavailable: false,
            can_send: can_send && !no_bots,
            thread,
            composer,
            aside: crate::chat_panels::aside(
                &self.pages,
                db,
                scope,
                Html::EMPTY,
                bot_states.as_ref(),
                self.uncertain_frame.as_deref(),
            )
            .await?,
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
            bilibi_tiling::subscribe_view(),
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
                    "leave_out_record" => {
                        self.left_out = self.pages.access.viewed_record(request.scope);
                    }
                    "include_record" => self.left_out = None,
                    "switch_on" => {
                        self.flash = Some(
                            crate::chat_panels::turn_on(
                                &self.pages,
                                request.db,
                                request.scope,
                                payload,
                            )
                            .await?,
                        );
                    }
                    "send_chat_message" => {
                        let values = params::string_values_checked(payload, 4_200)
                            .map_err(Error::refused)?;
                        let raw_text = values.get("message").map(String::as_str).unwrap_or("");
                        self.draft_message = raw_text.to_owned();
                        self.message_error = None;
                        let routed = auto_address_single_app(
                            &self.pages,
                            request.db,
                            request.scope,
                            raw_text,
                        )
                        .await;
                        let message = Outgoing {
                            body: &routed,
                            with_page: carries_page(&self.pages, request.scope, &mut self.left_out),
                        };
                        match self
                            .pages
                            .access
                            .send_chat_message(
                                request.db,
                                request.scope,
                                &self.conversation_id,
                                message,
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
                            &mut self.uncertain_frame,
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

struct ComposerIds {
    id: &'static str,
    form_id: &'static str,
    event: &'static str,
    field_id: &'static str,
    no_apps_id: &'static str,
    no_apps_link_id: &'static str,
}

/// Whether the next message carries the page the person has open. Leaving a
/// record out lasts until they send from another page.
fn carries_page(pages: &Pages, scope: &Scope, left_out: &mut Option<Reference>) -> bool {
    if left_out.is_some() && *left_out != pages.access.viewed_record(scope) {
        *left_out = None;
    }
    left_out.is_none()
}

async fn auto_address_single_app(
    pages: &Pages,
    db: &mut Db,
    scope: &Scope,
    raw_text: &str,
) -> String {
    let trimmed = raw_text.trim();
    if trimmed.is_empty() || trimmed.starts_with('@') {
        return raw_text.to_owned();
    }
    let apps = pages
        .access
        .addressable_chat_apps(db, scope)
        .await
        .unwrap_or_default();
    if apps.len() == 1 {
        format!("@{} {trimmed}", apps[0].handle)
    } else {
        raw_text.to_owned()
    }
}

/// Which slice of messages a thread shows, and how it names their records.
struct ThreadPlace<'a> {
    path: &'a str,
    about: Option<&'a Reference>,
    before_seq: Option<i64>,
    has_older: bool,
    records: &'a chat_about::Records,
    framed: bool,
}

fn render_thread(
    display: &bilibi_datetime::DisplayContext,
    apps: &[crate::chat::AddressableApp],
    raw_messages: Vec<crate::chat::ChatMessage>,
    place: ThreadPlace<'_>,
) -> Result<Html> {
    let delivery: HashMap<i64, (bool, bool)> = apps
        .iter()
        .map(|app| (app.connection_id, (app.listening, app.has_push)))
        .collect();
    let oldest_seq = raw_messages.first().map(|m| m.seq);
    // The newest reply shown, for the open tab's notification (`ReplyNotifier`).
    let latest_reply = raw_messages
        .iter()
        .rev()
        .find(|msg| msg.direction != "staff")
        .map(|msg| (msg.id.clone(), format!("@{}", msg.app_handle)));
    let messages = raw_messages
        .into_iter()
        .map(|msg| {
            let from_staff = msg.direction == "staff";
            let badge = if from_staff {
                let (listening, has_push) = delivery
                    .get(&msg.connection_id)
                    .copied()
                    .unwrap_or((false, false));
                status_badge(
                    &msg.status,
                    listening,
                    has_push && msg.failure_reason.is_none(),
                )?
            } else {
                Html::EMPTY
            };
            let when = Html::render(&ChatInstant {
                instant: instant(display, format!("chat-msg-{}-at", msg.id), msg.created_at)?,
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
            // A narrowed thread names its record once, above the messages.
            let about = match &msg.about {
                Some(record) if from_staff && place.about.is_none() => place.records.pill(
                    record,
                    format!("chat-msg-{}-about", msg.id),
                    place.framed,
                )?,
                _ => Html::EMPTY,
            };
            Ok(ThreadMessage {
                id: msg.id,
                about,
                author,
                author_meta,
                status_badge: badge,
                when,
                body: msg.body,
                failure_reason: msg.failure_reason,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let href = |before| params::address(place.path, &chat_about::query(place.about, before));
    let earlier_href = place
        .has_older
        .then_some(oldest_seq)
        .flatten()
        .map(|seq| href(Some(seq)));
    let latest_href = place.before_seq.map(|_| href(None));
    let thread_empty = Html::render(
        &EmptyState::missing(
            "No messages yet",
            "Write a message below to delegate a task.",
        )
        .id("chat-thread-empty"),
    )
    .map_err(|_| Error::Internal)?;
    let mut thread = Html::render(&MessageThread {
        id: "chat-messages".into(),
        messages,
        empty: thread_empty,
        earlier_href,
        latest_href,
    })
    .map_err(|_| Error::Internal)?;
    let (latest, author) = latest_reply.unwrap_or_default();
    thread.push(
        &Html::render(&ReplyNotifier {
            id: "chat-reply-notifier".into(),
            latest,
            author,
        })
        .map_err(|_| Error::Internal)?,
    );
    Ok(thread)
}

fn render_composer(
    display: &bilibi_datetime::DisplayContext,
    apps: &[crate::chat::AddressableApp],
    default_app_handle: Option<&str>,
    about: Html,
    draft_message: &str,
    message_error: Option<&str>,
    ids: ComposerIds,
) -> Result<Html> {
    let no_apps_link = Html::render(&AiConnectLink {
        id: ids.no_apps_link_id,
    })
    .map_err(|_| Error::Internal)?;
    let no_apps_empty = Html::render(
        &EmptyState::missing(
            "Activate AI assist to get started",
            "Copy the prompt under Connect your AI into your AI app, or open AI Connect to activate an existing connection.",
        )
        .id(ids.no_apps_id)
        .action(no_apps_link),
    )
    .map_err(|_| Error::Internal)?;
    let placeholder = if apps.len() == 1 {
        format!("Ask @{} to do something…", apps[0].handle)
    } else {
        "What do you need done? (use @name to pick an AI)".into()
    };
    let help_text = if apps.len() <= 1 {
        None
    } else if let Some(handle) = default_app_handle {
        Some(format!("Goes to @{handle} unless you @mention another AI."))
    } else {
        Some("Use @name to pick which AI handles this.".into())
    };
    let mut message_field = Field::named("message")
        .id(ids.field_id)
        .kind(InputKind::Textarea)
        .label("Message")
        .value(draft_message)
        .placeholder(&placeholder);
    if let Some(hint) = help_text.as_deref() {
        message_field = message_field.hint(hint);
    }
    if let Some(err) = message_error {
        message_field = message_field.error(err);
    }
    let send_actions = Html::render(&SendActions).map_err(|_| Error::Internal)?;
    let mut lines = Vec::new();
    for app in apps
        .iter()
        .filter(|app| !crate::chat_wake::needs_notice(app))
    {
        let state = if app.has_push {
            "Push ready"
        } else if app.listening {
            "Listening"
        } else {
            "Reads messages when it next checks in"
        };
        let mut line = Html::text(&format!("@{} · {state}", app.handle));
        if !app.has_push {
            if let Some(at) = app.heard_at {
                line.push(&Html::text(" · "));
                let when = instant(display, format!("chat-heard-{}", app.connection_id), at)?;
                line.push(
                    &Html::render(&ChatInstant { instant: when }).map_err(|_| Error::Internal)?,
                );
            }
        }
        lines.push(line);
    }
    // A message waits for an app that is not listening: say so and offer the
    // next step above the presence list, without repeating it below.
    let mut presence = crate::chat_wake::lines(display, apps)?;
    if !lines.is_empty() {
        presence.push(&Html::render(&AppPresence { lines }).map_err(|_| Error::Internal)?);
    }
    let choices = apps
        .iter()
        .map(|app| MentionChoice {
            handle: app.handle.clone(),
            label: app.label.clone(),
        })
        .collect();
    let mut composer = presence;
    composer.push(&about);
    composer.push(
        &Html::render(&MentionInput {
            id: ids.id.into(),
            form_id: ids.form_id.into(),
            event: ids.event.into(),
            chips_label: "Ask:".into(),
            choices,
            empty_choices: no_apps_empty,
            menu_label: "Connected AI".into(),
            field: message_field,
            actions: send_actions,
        })
        .map_err(|_| Error::Internal)?,
    );
    Ok(composer)
}

fn status_badge(code: &str, listening: bool, has_push: bool) -> Result<Html> {
    let (kind, label) = match code {
        "queued" if has_push => (BadgeKind::Neutral, "Sending"),
        "queued" if listening => (BadgeKind::Neutral, "Queued"),
        "queued" => (BadgeKind::Neutral, "Waiting"),
        "delivered" => (BadgeKind::Plain, "Delivered"),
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
