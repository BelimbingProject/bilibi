//! Shared message thread and `@handle` mention composer primitives.
use crate::{Field, Html};
use askama::Template;
use serde::Serialize;

/// One rendered segment of a [`ThreadMessage`] body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BodyPart {
    Text(String),
    Link { href: String, label: String },
}

/// One rendered message inside a [`MessageThread`].
#[derive(Clone, Debug)]
pub struct ThreadMessage {
    pub id: String,
    pub author: String,
    pub author_meta: String,
    /// The record the message is about, as its pill; empty for none.
    pub about: Html,
    pub status_badge: Html,
    pub when: Html,
    pub body: String,
    pub failure_reason: Option<String>,
}

impl ThreadMessage {
    /// Splits `body` into plain text and clickable `http://` / `https://` links.
    pub fn body_parts(&self) -> Vec<BodyPart> {
        let mut parts = Vec::new();
        let mut rest = self.body.as_str();
        while !rest.is_empty() {
            let next = rest
                .find("https://")
                .into_iter()
                .chain(rest.find("http://"))
                .min();
            let Some(start) = next else {
                parts.push(BodyPart::Text(rest.to_owned()));
                break;
            };
            if start > 0 {
                parts.push(BodyPart::Text(rest[..start].to_owned()));
            }
            let tail = &rest[start..];
            let end = tail
                .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | '`'))
                .unwrap_or(tail.len());
            let mut url = &tail[..end];
            while let Some(trimmed) = url.strip_suffix(&['.', ',', ';', ':', '!', '?', ')'][..]) {
                url = trimmed;
            }
            let consumed = url.len();
            if consumed > "https://".len() {
                parts.push(BodyPart::Link {
                    href: url.to_owned(),
                    label: url.to_owned(),
                });
                rest = &tail[consumed..];
            } else {
                parts.push(BodyPart::Text(tail[..end].to_owned()));
                rest = &tail[end..];
            }
        }
        parts
    }
}

/// Ordered conversation thread with optional navigation links to earlier/latest
/// pages and an empty state.
#[derive(Template, Clone, Debug)]
#[template(path = "message_thread.html")]
pub struct MessageThread {
    pub id: String,
    pub messages: Vec<ThreadMessage>,
    pub empty: Html,
    pub earlier_href: Option<String>,
    pub latest_href: Option<String>,
}

/// One `@handle` choice offered by [`MentionInput`].
#[derive(Clone, Debug, Serialize)]
pub struct MentionChoice {
    pub handle: String,
    pub label: String,
}

/// Composer owning the `ChatMention` hook container, handle chips, ARIA listbox
/// menu, and textarea form.
#[derive(Template, Clone, Debug)]
#[template(path = "mention_input.html")]
pub struct MentionInput {
    pub id: String,
    pub form_id: String,
    pub event: String,
    pub chips_label: String,
    pub choices: Vec<MentionChoice>,
    pub empty_choices: Html,
    pub menu_label: String,
    pub field: Field,
    pub actions: Html,
}

impl MentionInput {
    pub fn handles_json(&self) -> String {
        serde_json::to_string(&self.choices).unwrap_or_else(|_| "[]".into())
    }
}

/// Tells the open tab when an AI app replies: the `ReplyNotifier` hook shows a
/// browser notification (the app's name, never the reply) when the newest
/// reply changes while the person is not looking at the tab. The button asks
/// for notification permission, and only a click ever does; the control stays
/// hidden when the browser has no notifications or the person already
/// answered, so a denial is quiet. Render it beside the thread; `latest` is
/// the newest reply's message ID, empty when there is none.
#[derive(Template, Clone, Debug)]
#[template(path = "reply_notifier.html")]
pub struct ReplyNotifier {
    pub id: String,
    pub latest: String,
    pub author: String,
}
