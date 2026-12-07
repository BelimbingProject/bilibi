//! Shared message thread and `@handle` mention composer primitives.
use crate::{Field, Html};
use askama::Template;

/// One rendered message inside a [`MessageThread`].
#[derive(Clone, Debug)]
pub struct ThreadMessage {
    pub id: String,
    pub author: String,
    pub author_meta: String,
    pub status_badge: Html,
    pub when: Html,
    pub body: String,
    pub failure_reason: Option<String>,
}

/// Ordered conversation thread with optional pagination controls and an empty state.
#[derive(Template, Clone, Debug)]
#[template(path = "message_thread.html")]
pub struct MessageThread {
    pub id: String,
    pub messages: Vec<ThreadMessage>,
    pub empty: Html,
    pub pager: Html,
}

/// One `@handle` choice offered by [`MentionInput`].
#[derive(Clone, Debug)]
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
    pub handles_json: String,
    pub chips_label: String,
    pub choices: Vec<MentionChoice>,
    pub empty_choices: Html,
    pub menu_label: String,
    pub field: Field,
    pub actions: Html,
}
