//! The wake line on the chat page: a message waits for an AI app that is not
//! listening, so the page says so in one line and gives the person the next
//! step. No outside system can wake the app (ADR 40), so the step is to open
//! it with a ready sentence where its maker documents a link that does so,
//! and to copy the sentence everywhere else.
//!
//! The sentence is fixed text. No secret, address or message text goes into
//! it or into a link, so a link that reaches another program leaks nothing.
use crate::{
    chat::AddressableApp,
    web::{instant, Instant},
};
use askama::Template;
use bilibi_database::{Error, Result};
use bilibi_datetime::DisplayContext;
use bilibi_ui::{Alert, Button, ButtonVariant, Cluster, CopyButton, Html, StatusKind};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

/// Everything but the characters a query leaves alone, so the sentence's
/// underscores and full stop stay readable in the link.
const QUERY: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.');

/// What the person asks the AI app to do. It names the two chat tools, so an
/// app that never saw Bilibi chat still knows what to call.
pub(crate) const WAKE_SENTENCE: &str =
    "Check my Bilibi chat: collect messages with chat_next and answer each one with chat_reply.";

/// How the page offers to wake one AI app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Wake {
    /// Claude Desktop: `claude://claude.ai/new?q=` opens a chat with the
    /// sentence typed in; the person presses Enter.
    ClaudeDesktop,
    /// Claude Code: `claude-cli://open?q=` opens a session with the sentence
    /// typed in; the person presses Enter.
    ClaudeCode,
    /// No documented link: copy the sentence.
    Copy,
}

impl Wake {
    /// The app's wake offer from the name it registered with. Only Claude
    /// Desktop and Claude Code document a link that opens the app with text
    /// ready (Anthropic help, "Open Claude Desktop with a link", and Claude
    /// Code "Deep links"). Add another app here only when its maker documents
    /// such a link; every other app copies the sentence.
    pub(crate) fn of(agent_id: &str) -> Self {
        let name = agent_id.to_ascii_lowercase();
        if name.contains("claude code") || name.contains("claude-code") {
            Self::ClaudeCode
        } else if name.starts_with("claude") {
            Self::ClaudeDesktop
        } else {
            Self::Copy
        }
    }

    fn href(self) -> Option<String> {
        let query = utf8_percent_encode(WAKE_SENTENCE, QUERY);
        match self {
            Self::ClaudeDesktop => Some(format!("claude://claude.ai/new?q={query}")),
            Self::ClaudeCode => Some(format!("claude-cli://open?q={query}")),
            Self::Copy => None,
        }
    }
}

#[derive(Template)]
#[template(
    source = r#"{% import "datetime.html" as time %}<span>{{ label }} · {% if overdue %}Waiting for a reply{% else %}Reads messages when it next checks in{% endif %}{% if let Some(heard) = heard %} · Last checked {% call time::datetime(instant=heard) %}{% endcall %}{% endif %}</span>"#,
    ext = "html"
)]
struct WakeStatus<'a> {
    label: &'a str,
    heard: Option<Instant>,
    overdue: bool,
}

/// Whether `app` gets a waiting notice above the composer instead of a second
/// check-in line in the presence list.
pub(crate) fn needs_notice(app: &AddressableApp) -> bool {
    app.overdue > 0 || (app.waiting > 0 && !app.has_push && !app.listening)
}

/// One calm line for each non-push app that has chat waiting and is not
/// actively polling; empty when there is none.
pub(crate) fn lines(display: &DisplayContext, apps: &[AddressableApp]) -> Result<Html> {
    let mut html = Html::EMPTY;
    for app in apps.iter().filter(|app| needs_notice(app)) {
        html.push(&line(display, app)?);
    }
    Ok(html)
}

fn line(display: &DisplayContext, app: &AddressableApp) -> Result<Html> {
    let id = format!("chat-wake-{}", app.connection_id);
    let heard = app
        .heard_at
        .map(|at| instant(display, format!("chat-heard-{}", app.connection_id), at))
        .transpose()?;
    let mut parts = vec![Html::render(&WakeStatus {
        label: &app.label,
        heard,
        overdue: app.overdue > 0,
    })
    .map_err(|_| Error::Internal)?];
    if let Some(href) = app.app_url.clone().or_else(|| app.wake.href()) {
        parts.push(
            Html::render(&Button {
                id: &format!("{id}-open"),
                href: &href,
                body: Html::text(&format!("Open {}", app.label)),
                variant: ButtonVariant::Secondary,
                ..Button::default()
            })
            .map_err(|_| Error::Internal)?,
        );
    }
    parts.push(Html::text("Copy what to ask"));
    parts.push(
        Html::render(&CopyButton {
            id: &format!("{id}-copy"),
            text: WAKE_SENTENCE,
            label: "Copy what to ask",
        })
        .map_err(|_| Error::Internal)?,
    );
    let body = Html::render(&Cluster { parts }).map_err(|_| Error::Internal)?;
    Html::render(&Alert {
        kind: StatusKind::Info,
        id: &id,
        class: "mb-2",
        body,
    })
    .map_err(|_| Error::Internal)
}
