//! The chat page's bot status card, connect prompt, open review cards, Show
//! links, and one-click bot actions (`work_here`, `switch_on`).
//!
//! Review cards use the same App frame as `/ai/reviews/{id}`. That route is
//! not a tile, so the card stays on the chat page instead of navigating it.
use crate::{
    bot_state::BotStates,
    chat_web::LocalFlash,
    setup_prompt::{self, connect_block},
    web::{BrowserReviewPage, Pages},
    OAuthError,
};
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_system::Instance;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{LiveBody, Subscription},
    ActionLink, AppFrame, Button, ButtonVariant, Fold, Html, StatusKind,
};
use serde_json::Value;
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// The next moment the composer's presence changes by itself: the earliest
/// listening window closing, as epoch milliseconds (`0` when nothing is
/// listening). Every render records it and one subscription wakes the page at
/// that moment, so **Listening** cannot outlive its window on an open page.
#[derive(Default)]
pub(crate) struct PresenceExpiry {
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
    pub(crate) fn record(&self, apps: &[crate::chat::AddressableApp]) {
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

    pub(crate) fn subscribe(self: &Arc<Self>, scope: &Scope) -> Subscription {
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

pub(crate) async fn aside(
    pages: &Pages,
    db: &mut Db,
    scope: &Scope,
    presence: Html,
    bot_states: Option<&BotStates>,
) -> Result<Html> {
    let mut html = presence;
    html.push(&reviews(pages, db, scope).await?);
    html.push(&offers(scope));
    if let Some(states) = bot_states {
        if states.has_any_connection() {
            html.push(&bot_status_card(states)?);
            html.push(&prompt(pages, db, scope, false).await?);
        } else {
            html.push(&prompt(pages, db, scope, true).await?);
        }
    }
    Ok(html)
}

/// Handles one-click bot recovery actions (`work_here`, `switch_on`) from
/// `/ai/chat` and `/ai/chat/{id}`. Returns `Some(flash)` when the event was
/// handled, or `None` for any other event type.
pub(crate) async fn handle_bot_action(
    pages: &Pages,
    db: &mut Db,
    scope: &Scope,
    event_type: &str,
    payload: &Value,
) -> Result<Option<LocalFlash>> {
    if !matches!(event_type, "work_here" | "switch_on") {
        return Ok(None);
    }
    let Some(id) = payload
        .get("id")
        .and_then(Value::as_str)
        .and_then(|raw| raw.parse::<i64>().ok())
        .filter(|id| *id > 0)
    else {
        return Ok(Some(LocalFlash {
            kind: StatusKind::Error,
            message: "Invalid AI connection.",
        }));
    };
    match event_type {
        "work_here" => match pages.access.work_in_current_tenant(db, scope, id).await {
            Ok(true) => Ok(Some(LocalFlash {
                kind: StatusKind::Success,
                message: "AI bot switched to this tenant.",
            })),
            Ok(false) => Ok(Some(LocalFlash {
                kind: StatusKind::Info,
                message: "That AI bot already works in this tenant.",
            })),
            Err(OAuthError::NotFound | OAuthError::Other(Error::NotFound)) => {
                Ok(Some(LocalFlash {
                    kind: StatusKind::Error,
                    message: "That connection is no longer active.",
                }))
            }
            Err(OAuthError::Other(error)) => Err(error),
            Err(_) => Ok(Some(LocalFlash {
                kind: StatusKind::Error,
                message: "That AI bot could not be switched to this tenant.",
            })),
        },
        "switch_on" => match pages.access.set_enabled(db, scope, id, true).await {
            Ok(()) => Ok(Some(LocalFlash {
                kind: StatusKind::Success,
                message: "AI bot turned on.",
            })),
            Err(OAuthError::NotFound | OAuthError::Other(Error::NotFound)) => {
                Ok(Some(LocalFlash {
                    kind: StatusKind::Error,
                    message: "That connection is no longer active.",
                }))
            }
            Err(OAuthError::Other(error)) => Err(error),
            Err(_) => Ok(Some(LocalFlash {
                kind: StatusKind::Error,
                message: "That AI bot could not be turned on.",
            })),
        },
        _ => Ok(None),
    }
}

/// Answers one review card on the chat page. The returned events go to that
/// card; the caller renders the chat page itself.
pub(crate) async fn review_bridge(
    pages: &Pages,
    db: &mut Db,
    scope: &Scope,
    payload: &Value,
) -> Result<LiveBody> {
    let frame = payload.get("frame").and_then(Value::as_str).unwrap_or("");
    let Some(review) = frame.strip_prefix("review-card-") else {
        return Err(Error::Invalid);
    };
    let review_id = review.len() == 32
        && review
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !review_id {
        return Err(Error::Invalid);
    }
    let page = BrowserReviewPage::for_frame(pages.clone(), review.to_owned(), frame.to_owned());
    page.answer(db, scope, payload).await
}

struct OtherTenantRow {
    row_key: String,
    label: String,
    status: String,
    action: Html,
}

struct PausedRow {
    row_key: String,
    label: String,
    status: String,
    action: Html,
}

struct DisconnectedRow {
    id: i64,
    label: String,
    status: String,
}

#[derive(Template)]
#[template(path = "chat_bot_status.html")]
struct ChatBotStatusView {
    heading: &'static str,
    intro: &'static str,
    other_tenant: Vec<OtherTenantRow>,
    paused: Vec<PausedRow>,
    disconnected: Vec<DisconnectedRow>,
    footer_actions: Vec<Html>,
}

fn bot_status_card(states: &BotStates) -> Result<Html> {
    let has_active_other = states.has_active_other_tenant();
    let has_other = !states.other_tenant.is_empty();
    let has_paused = !states.paused.is_empty();
    let has_disconnected = !states.disconnected.is_empty();
    let any_switchable = states.other_tenant.iter().any(|bot| bot.can_switch);
    let any_turn_on = states.paused.iter().any(|bot| bot.can_turn_on);

    let (heading, intro) = match (has_active_other, has_other, has_paused, has_disconnected) {
        (true, true, false, false) => (
            "Your AI is working in another tenant",
            if any_switchable {
                "Switch a bot to this tenant to chat with it here."
            } else {
                "Your existing bots are limited to another tenant. Connect a bot here or open AI Connect."
            },
        ),
        (false, false, true, false) => (
            "Your AI is paused",
            if any_turn_on {
                "Turn a bot back on to chat with it here."
            } else {
                "Your existing bots are paused in another tenant. Connect a bot here or open AI Connect."
            },
        ),
        (false, false, false, true) => (
            "Your AI disconnected",
            "Reconnect your AI bot below or in AI Connect to start chatting again.",
        ),
        _ => (
            "No AI bot is active in this tenant",
            if any_switchable || any_turn_on {
                "Switch a bot here or turn one on to start chatting."
            } else {
                "Open AI Connect or connect another AI below to chat in this tenant."
            },
        ),
    };

    let mut other_tenant = Vec::with_capacity(states.other_tenant.len());
    for bot in &states.other_tenant {
        let status = if bot.can_switch {
            match bot.tenant.as_deref() {
                Some(tenant) if !bot.working_tenant_ai_enabled => {
                    format!("AI Connect is off in {tenant}")
                }
                Some(tenant) => format!("Working in {tenant}"),
                None => "In another tenant (no longer available)".to_owned(),
            }
        } else {
            match bot.tenant.as_deref() {
                Some(tenant) if !bot.working_tenant_ai_enabled => {
                    format!("AI Connect is off in {tenant}")
                }
                Some(tenant) => format!("Connected in {tenant} only"),
                None => "Connected in another tenant only".to_owned(),
            }
        };
        let action = if bot.can_switch {
            let id_str = bot.id.to_string();
            let btn_id = format!("ai-chat-work-here-{}", bot.id);
            Html::render(&Button {
                id: &btn_id,
                button_type: "button",
                variant: ButtonVariant::Primary,
                event: "work_here",
                name: "id",
                value: &id_str,
                working: "Switching…",
                body: Html::text("Work in this tenant"),
                ..Button::default()
            })
            .map_err(|_| Error::Internal)?
        } else {
            Html::EMPTY
        };
        other_tenant.push(OtherTenantRow {
            row_key: bot.row_key.clone(),
            label: bot.label.clone(),
            status,
            action,
        });
    }

    let mut paused = Vec::with_capacity(states.paused.len());
    for bot in &states.paused {
        let (status, action) = if bot.can_turn_on {
            let id_str = bot.id.to_string();
            let btn_id = format!("ai-chat-turn-on-{}", bot.id);
            let button = Html::render(&Button {
                id: &btn_id,
                button_type: "button",
                variant: ButtonVariant::Primary,
                event: "switch_on",
                name: "id",
                value: &id_str,
                working: "Turning on…",
                body: Html::text("Turn on"),
                ..Button::default()
            })
            .map_err(|_| Error::Internal)?;
            ("Paused".to_owned(), button)
        } else {
            let status = match bot.tenant.as_deref() {
                Some(tenant) => format!("Paused in {tenant}"),
                None => "Paused in another tenant".to_owned(),
            };
            (status, Html::EMPTY)
        };
        paused.push(PausedRow {
            row_key: bot.row_key.clone(),
            label: bot.label.clone(),
            status,
            action,
        });
    }

    let disconnected = states
        .disconnected
        .iter()
        .map(|bot| DisconnectedRow {
            id: bot.id,
            label: bot.label.clone(),
            status: match bot.reason {
                Some(reason) => format!("Connection ended — {reason}."),
                None => "Connection ended.".to_owned(),
            },
        })
        .collect();

    let ai_connect = Html::render(&ActionLink {
        id: "chat-list-no-apps-link",
        icon: "manage",
        title: "Open AI Connect",
        href: "/settings/ai-connections",
        method: "",
        body: Html::text("Open AI Connect"),
    })
    .map_err(|_| Error::Internal)?;

    Html::render(&ChatBotStatusView {
        heading,
        intro,
        other_tenant,
        paused,
        disconnected,
        footer_actions: vec![ai_connect],
    })
    .map_err(|_| Error::Internal)
}

async fn reviews(pages: &Pages, db: &mut Db, scope: &Scope) -> Result<Html> {
    let open = pages
        .reviews
        .open_for(db, scope)
        .await
        .map_err(|error| match error {
            bilibi_agent_api::Error::Backend(error) => error,
            _ => Error::Internal,
        })?;
    let mut html = Html::EMPTY;
    for (id, _title) in open {
        let frame = format!("review-card-{id}");
        let src = bilibi_ui::Assets::url("/assets/review-entries-v1.html");
        html.push(
            &Html::render(&AppFrame {
                id: &frame,
                src,
                title: "Review entries",
            })
            .map_err(|_| Error::Internal)?,
        );
    }
    Ok(html)
}

fn offers(scope: &Scope) -> Html {
    let mut html = Html::EMPTY;
    for offer in bilibi_tiling::offers(scope.tenant(), scope.user()) {
        let id = format!("ai-chat-show-{}", offer.id);
        let link = Html::render(&ShowLink {
            id: &id,
            path: &offer.path,
        })
        .unwrap_or(Html::EMPTY);
        html.push(&link);
    }
    html
}

async fn prompt(pages: &Pages, db: &Db, scope: &Scope, open: bool) -> Result<Html> {
    if scope.impersonator().is_some() || scope.agent().is_some() {
        return Ok(Html::EMPTY);
    }
    let client = db.get().await?;
    let instance = Instance::resolve(&pages.settings, &**client).await?;
    let text = setup_prompt::prompt(&instance);
    let address = setup_prompt::address(&instance);
    let mut block = connect_block(
        "ai-chat",
        &text,
        &address,
        crate::offers_plugin(scope, &instance.origin),
    )?;
    if open {
        block.push(&Html::render(&ManageBotsNote).map_err(|_| Error::Internal)?);
    }
    Html::render(&Fold {
        id: "ai-chat-connect",
        title: if open {
            "Connect your AI"
        } else {
            "Connect another AI"
        },
        summary: "",
        open,
        body: block,
    })
    .map_err(|_| Error::Internal)
}

/// The latest conversation, or the list when there is none.
pub(crate) async fn chat_target(
    db: &mut Db,
    scope: &Scope,
    pages: &Pages,
    chat_open: bool,
) -> String {
    if !chat_open {
        return String::new();
    }
    match pages.access.list_conversations(db, scope, "", 1, 0).await {
        Ok((rows, _)) => rows
            .first()
            .map(|row| format!("{}/{}", crate::chat_web::CHAT_LIST_PATH, row.id))
            .unwrap_or_else(|| crate::chat_web::CHAT_LIST_PATH.to_owned()),
        Err(_) => crate::chat_web::CHAT_LIST_PATH.to_owned(),
    }
}

#[derive(Template)]
#[template(
    source = r#"<p class="text-xs text-ink-muted">Already connected? <a id="chat-list-no-apps-link" href="/settings/ai-connections" data-workspace-show="/settings/ai-connections" class="{{ bilibi_ui::DEMOTED_ACTION_CLASS }}">Open AI Connect</a> to activate it.</p>"#,
    ext = "html"
)]
struct ManageBotsNote;

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}<span class="mr-2 inline-flex" data-workspace-show="{{ path }}">{% call ui::button(id=id, href=path) %}Show{% endcall %}</span>"#,
    ext = "html"
)]
struct ShowLink<'a> {
    id: &'a str,
    path: &'a str,
}
