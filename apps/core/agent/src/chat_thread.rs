//! The thread and the composer both chat pages draw.
use crate::{
    chat_about,
    web::{instant, Instant},
};
use askama::Template;
use bilibi_database::{Error, Result};
use bilibi_records::Reference;
use bilibi_ui::{
    params, Badge, BadgeKind, EmptyState, Field, Html, InputKind, MentionChoice, MentionInput,
    MessageThread, ReplyNotifier, ThreadMessage,
};
use std::collections::HashMap;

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

pub(crate) struct ComposerIds {
    pub(crate) id: &'static str,
    pub(crate) form_id: &'static str,
    pub(crate) event: &'static str,
    pub(crate) field_id: &'static str,
    pub(crate) no_apps_id: &'static str,
    pub(crate) no_apps_link_id: &'static str,
}

/// Which slice of messages a thread shows, and how it names their records.
pub(crate) struct ThreadPlace<'a> {
    pub(crate) path: &'a str,
    pub(crate) about: Option<&'a Reference>,
    pub(crate) before_seq: Option<i64>,
    pub(crate) has_older: bool,
    pub(crate) records: &'a chat_about::Records,
    pub(crate) framed: bool,
}

pub(crate) fn render_thread(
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

pub(crate) fn render_composer(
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
