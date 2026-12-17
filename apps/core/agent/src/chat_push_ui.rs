//! Push delivery configuration modal for `/settings/ai-connections`.
use crate::ConnectionSummary;
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{Alert, Button, ButtonVariant, CopyButton, Field, Html, InputKind, StatusKind};
use serde_json::{json, Value};

#[derive(Clone, Debug)]
pub(crate) struct PendingChatPush {
    pub id: i64,
    pub app: String,
    pub configured: bool,
    pub push_url: String,
    pub app_url: String,
    pub rotate_secret: bool,
    pub last_status: Option<i16>,
    pub last_error: Option<String>,
    pub error: Option<String>,
    /// One-time signing secret returned immediately after save/rotate; cleared on close.
    pub issued_secret: Option<String>,
}

impl PendingChatPush {
    pub(crate) fn open(row: ConnectionSummary) -> Self {
        Self {
            id: row.id,
            app: row.label,
            configured: row.chat_push_configured,
            push_url: row.chat_push_url.unwrap_or_default(),
            app_url: row.chat_app_url.unwrap_or_default(),
            rotate_secret: false,
            last_status: row.chat_push_last_status,
            last_error: row.chat_push_last_error,
            error: None,
            issued_secret: None,
        }
    }
}

pub(crate) enum SavePushOutcome {
    Saved,
    ShowSecret,
    Retry,
    Gone,
}

#[derive(Template)]
#[template(path = "chat_push_modal.html")]
struct ModalView<'a> {
    id: &'a str,
    form_id: &'a str,
    title: String,
    description: String,
    error: Html,
    body: Html,
    actions: Html,
    show_secret: bool,
}

#[derive(Template)]
#[template(
    source = r#"<div data-hook="ClipboardCopy" class="space-y-2">{{ notice }}<div class="flex flex-wrap items-center gap-2 rounded-md border border-control-line bg-surface-muted px-2.5 py-2"><code id="chat-push-issued-secret" class="min-w-0 flex-1 break-all text-xs">{{ secret }}</code>{{ copy }}</div></div>"#,
    ext = "html"
)]
struct IssuedSecretBody<'a> {
    notice: Html,
    secret: &'a str,
    copy: Html,
}

pub(crate) fn render_modal(pending: &PendingChatPush) -> Result<Html> {
    if let Some(secret) = &pending.issued_secret {
        let notice = Html::render(&Alert {
            kind: StatusKind::Success,
            id: "chat-push-secret-notice",
            body: Html::text(
                "Copy this signing secret now. Bilibi stores it encrypted and will not show it again.",
            ),
            ..Alert::default()
        })
        .map_err(|_| Error::Internal)?;
        let copy = Html::render(&CopyButton {
            id: "chat-push-secret-copy",
            text: secret,
            label: "Copy signing secret",
        })
        .map_err(|_| Error::Internal)?;
        let body = Html::render(&IssuedSecretBody {
            notice,
            secret,
            copy,
        })
        .map_err(|_| Error::Internal)?;
        let actions = Html::render(&Button {
            id: "chat-push-done",
            button_type: "button",
            event: "cancel_chat_push",
            variant: ButtonVariant::Primary,
            body: Html::text("Done"),
            ..Button::default()
        })
        .map_err(|_| Error::Internal)?;
        return Html::render(&ModalView {
            id: "connections-chat-push-dialog",
            form_id: "connections-chat-push-form",
            title: format!("Signing secret for {}", pending.app),
            description: "Verify the Bilibi-Signature header with HMAC-SHA256 over \"{timestamp}.{delivery_id}.\" + raw request body.".into(),
            error: Html::EMPTY,
            body,
            actions,
            show_secret: true,
        })
        .map_err(|_| Error::Internal);
    }

    let error = match &pending.error {
        Some(message) => Html::render(&Alert {
            kind: StatusKind::Error,
            id: "chat-push-error",
            body: Html::text(message),
            ..Alert::default()
        })
        .map_err(|_| Error::Internal)?,
        None => Html::EMPTY,
    };

    let mut body = Html::EMPTY;
    if let Some(last_error) = &pending.last_error {
        body.push(
            &Html::render(&Alert {
                kind: StatusKind::Info,
                id: "chat-push-last-outcome",
                body: Html::text(&format!("Last push attempt: {last_error}")),
                ..Alert::default()
            })
            .map_err(|_| Error::Internal)?,
        );
    } else if let Some(status) = pending.last_status {
        body.push(
            &Html::render(&Alert {
                kind: StatusKind::Info,
                id: "chat-push-last-outcome",
                body: Html::text(&format!("Last push delivery succeeded (HTTP {status}).")),
                ..Alert::default()
            })
            .map_err(|_| Error::Internal)?,
        );
    }

    let push_field = Field::named("push_url")
        .id("chat-push-url-input")
        .kind(InputKind::Url)
        .label("Push address")
        .value(&pending.push_url)
        .placeholder("https://bot.example/bilibi/chat")
        .hint("HTTPS address that receives signed chat.message events. Do not put secrets in the address — verify the signing secret instead. Leave blank to clear.");
    body.push(&Html::render(&push_field).map_err(|_| Error::Internal)?);

    let app_field = Field::named("app_url")
        .id("chat-app-url-input")
        .kind(InputKind::Text)
        .label("App link (optional)")
        .value(&pending.app_url)
        .placeholder("https://claude.ai or claude://…")
        .hint("Used for the Open button in AI Chat when push delivery is off.");
    body.push(&Html::render(&app_field).map_err(|_| Error::Internal)?);

    if pending.configured {
        let rotate = Field::named("rotate_secret")
            .id("chat-push-rotate-input")
            .kind(InputKind::Checkbox)
            .label("Rotate signing secret")
            .checked(pending.rotate_secret)
            .hint("Generate a new HMAC signing secret and show it once after saving.");
        body.push(&Html::render(&rotate).map_err(|_| Error::Internal)?);
    }

    let mut actions = Html::render(&Button {
        id: "chat-push-save",
        button_type: "submit",
        variant: ButtonVariant::Primary,
        working: "Saving…",
        body: Html::text("Save"),
        ..Button::default()
    })
    .map_err(|_| Error::Internal)?;
    actions.push(
        &Html::render(&Button {
            id: "chat-push-cancel",
            button_type: "button",
            event: "cancel_chat_push",
            body: Html::text("Cancel"),
            ..Button::default()
        })
        .map_err(|_| Error::Internal)?,
    );

    Html::render(&ModalView {
        id: "connections-chat-push-dialog",
        form_id: "connections-chat-push-form",
        title: format!("AI Chat delivery for {}", pending.app),
        description: "Push staff chat messages with page context directly to your bot, or leave blank so it collects messages when it checks in.".into(),
        error,
        body,
        actions,
        show_secret: false,
    })
    .map_err(|_| Error::Internal)
}

pub(crate) async fn save(
    db: &mut Db,
    scope: &Scope,
    credential: &str,
    pending: &mut PendingChatPush,
    push_url_raw: &str,
    app_url_raw: &str,
    rotate_secret: bool,
) -> Result<SavePushOutcome> {
    pending.push_url = push_url_raw.trim().to_owned();
    pending.app_url = app_url_raw.trim().to_owned();
    pending.rotate_secret = rotate_secret;
    pending.error = None;

    let push_val = if pending.push_url.is_empty() {
        Value::Null
    } else {
        Value::String(pending.push_url.clone())
    };
    let app_val = if pending.app_url.is_empty() {
        Value::Null
    } else {
        Value::String(pending.app_url.clone())
    };
    let input = json!({
        "id": pending.id,
        "push_url": push_val,
        "app_url": app_val,
        "rotate_secret": rotate_secret,
    });
    match crate::chat_push_ops::set_chat_push_from_page(db, scope, credential, input).await {
        Ok(envelope) => {
            let result = envelope.get("result").unwrap_or(&envelope);
            pending.configured = result
                .get("chat_push_configured")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            pending.push_url = result
                .get("chat_push_url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            pending.app_url = result
                .get("chat_app_url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            pending.rotate_secret = false;
            if let Some(secret) = result
                .get("signing_secret")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                pending.issued_secret = Some(secret.to_owned());
                Ok(SavePushOutcome::ShowSecret)
            } else {
                Ok(SavePushOutcome::Saved)
            }
        }
        Err(bilibi_agent_api::Error::InvalidInput(issues)) => {
            pending.error = Some(
                issues
                    .values()
                    .flat_map(|messages| messages.iter())
                    .next()
                    .cloned()
                    .unwrap_or_else(|| "Check the push address and try again.".into()),
            );
            Ok(SavePushOutcome::Retry)
        }
        Err(bilibi_agent_api::Error::NotFound) => Ok(SavePushOutcome::Gone),
        Err(bilibi_agent_api::Error::Backend(error)) => Err(error),
        Err(_) => {
            pending.error = Some("Could not save push delivery settings.".into());
            Ok(SavePushOutcome::Retry)
        }
    }
}
