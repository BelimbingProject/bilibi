//! Transport boundary for AI Connect chat (`chat_next`, `chat_reply`) and
//! message-bound tenant checks (`tenant_moved`).
//!
//! Chat is transport, not an operation contract (ADR 40): `base/agent_api`
//! defines the protocol boundary here while `core/agent` owns storage,
//! addressing, shutoff, rate limits, privacy and retention. The host wires the
//! concrete implementation into `/mcp` (`mcp::Session`) and `/api/v1`.
use crate::Result;
use bilibi_database::Db;
use bilibi_tenancy::Scope;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{future::Future, pin::Pin};

/// Optional argument/header carrying the chat message an AI app is acting on,
/// so Bilibi can refuse with `tenant_moved` if the connection now works in a
/// different tenant than the message.
pub const CHAT_MESSAGE_ID_ARGUMENT: &str = "chat_message_id";
/// HTTP header carrying `chat_message_id` on `/api/v1` and `/mcp`.
pub const CHAT_MESSAGE_ID_HEADER: &str = "x-bilibi-chat-message-id";

/// Input to `chat_next`.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ChatNextInput {
    /// Wait up to 25 seconds on a PostgreSQL notification before returning.
    pub wait_seconds: u64,
    /// Message IDs received earlier that the app is now acknowledging as read.
    pub ack: Vec<String>,
    /// Maximum messages to deliver in one call (1..=20, default 10).
    pub limit: Option<u32>,
}

/// Input to `chat_reply`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ChatReplyInput {
    /// Stable 32-character hex ID of the delivered staff message being answered.
    pub message_id: String,
    /// Optional conversation ID; when given it must match the message's conversation.
    #[serde(default)]
    pub conversation_id: Option<String>,
    /// Plain-text reply (1..=4,000 characters).
    pub text: String,
}

/// Structured refusal returned by [`ChatTransport`] so `/mcp` and `/api/v1`
/// preserve exact wire error codes (`tenant_moved`, `ai_tenant_off`,
/// `ai_switched_off`, `rate_limited`, `undelivered_message`,
/// `wrong_conversation`, etc.).
#[derive(Clone, Debug)]
pub struct ChatRefusal {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

impl ChatRefusal {
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }
}

pub type ChatFuture<'a, T = Value> =
    Pin<Box<dyn Future<Output = std::result::Result<T, ChatError>> + Send + 'a>>;

#[derive(Debug)]
pub enum ChatError {
    Refusal(ChatRefusal),
    Unauthorized,
    NotFound,
    Forbidden,
    Invalid { field: String, message: String },
    Backend(bilibi_database::Error),
}

impl From<bilibi_database::Error> for ChatError {
    fn from(error: bilibi_database::Error) -> Self {
        Self::Backend(error)
    }
}

/// Validates a 32-character lowercase hexadecimal chat identifier.
pub fn valid_chat_id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Implemented by `core/agent` and injected by `apps/web` into `/mcp` and
/// `/api/v1`.
pub trait ChatTransport: Send + Sync {
    /// Wait up to 25 seconds for messages addressed to the calling connection
    /// in `scope.tenant()`, acknowledging any `ack` message IDs first.
    fn next<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: ChatNextInput,
    ) -> ChatFuture<'a, Value>;

    /// Reply to one delivered message addressed to the calling connection.
    fn reply<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: ChatReplyInput,
    ) -> ChatFuture<'a, Value>;

    /// Recheck that `message_id` belongs to the calling connection in
    /// `scope.tenant()`. Returns `ChatError::Refusal` with code `tenant_moved`
    /// if the connection now works in a different tenant than the message.
    fn verify_message_tenant<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        message_id: &'a str,
    ) -> ChatFuture<'a, ()>;
}

/// Converts a [`ChatError`] into an Agent API [`crate::Error`] when a caller
/// only needs the generic error type.
pub fn into_agent_error(error: ChatError) -> Result<()> {
    Err(match error {
        ChatError::Refusal(refusal) => crate::invalid(refusal.code, refusal.message),
        ChatError::Unauthorized => crate::Error::Backend(bilibi_database::Error::Unauthorized),
        ChatError::NotFound => crate::Error::NotFound,
        ChatError::Forbidden => crate::Error::Forbidden,
        ChatError::Invalid { field, message } => crate::invalid(&field, message),
        ChatError::Backend(error) => crate::Error::Backend(error),
    })
}
