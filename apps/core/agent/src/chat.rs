//! Staff side of AI Chat (ADR 40): handles, conversations and sending, plus
//! the settings, limits and types the chat modules share.
//!
//! Staff start a conversation on `/ai/chat` and continue it on
//! `/ai/chat/{id}`, addressing one of their own switched-on AI apps with
//! `@handle` (a follow-up may omit it to reach the app that last replied).
//! `chat_transport.rs` serves the apps and `chat_shutoff.rs` fails messages
//! that can no longer be delivered. Message text stays out of audit and the
//! exchange log; `chat_privacy.rs` registers messages and conversation titles
//! as a personal-data store with a tenant retention setting (default 90 days).
use crate::{self_service, tenant_switch, AgentAccess, OAuthError};
use bilibi_agent_api::{valid_chat_id, ChatError, ChatRefusal};
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_records::Reference;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    time::{Duration, SystemTime},
};
use tokio_postgres::Transaction;

/// PostgreSQL LISTEN/NOTIFY channel for chat message delivery and shutoff wakes.
pub(crate) const CHAT_NOTIFY_CHANNEL: &str = "bilibi_agent_chat";
/// Tenant setting: days to retain chat messages before scheduled deletion (default 90).
pub const CHAT_RETENTION_DAYS: &str = "agent_chat.retention_days";
/// Tenant setting: maximum `chat_reply` calls per connection per minute (default 30).
pub const CHAT_REPLIES_PER_MINUTE: &str = "agent_chat.replies_per_minute";
/// Tenant setting: maximum queued + unacknowledged delivered messages per connection (default 50).
pub const CHAT_MAX_QUEUED: &str = "agent_chat.max_queued_per_connection";
/// Tenant setting: maximum conversations one person may have (default 100).
pub const CHAT_MAX_CONVERSATIONS: &str = "agent_chat.max_conversations_per_person";
/// Maximum plain-text length of a chat message in Unicode scalar values.
pub const MAX_MESSAGE_CHARS: usize = 4_000;
/// Maximum conversation title length in Unicode scalar values.
pub const MAX_TITLE_CHARS: usize = 200;
/// Number of messages loaded per page in a conversation thread.
pub(crate) const THREAD_PAGE_SIZE: i64 = 50;
/// Maximum replies an AI app may send to one staff message.
pub const MAX_REPLIES_PER_MESSAGE: i64 = 5;
pub(crate) const REASON_TENANT_OFF: &str = "An administrator turned AI Connect off in this tenant.";
pub(crate) const REASON_SWITCHED_OFF: &str = "The AI bot was switched off.";
pub(crate) const REASON_REVOKED: &str = "The AI connection was revoked.";
pub(crate) const REASON_TENANT_UNAVAILABLE: &str =
    "Your access to this tenant is no longer available.";
/// How recently `chat_next` must have run for the app to count as listening.
/// `chat_next` waits at most 25 seconds, so this covers an open poll and the gap before the next one.
pub const CHAT_LISTENING: Duration = Duration::from_secs(90);

/// Whether `heard_at` is inside [`CHAT_LISTENING`] of `now`.
pub fn chat_app_listening(heard_at: Option<SystemTime>, now: SystemTime) -> bool {
    heard_at.is_some_and(|at| {
        now.duration_since(at)
            .is_ok_and(|waited| waited <= CHAT_LISTENING)
    })
}
pub(crate) const REASON_TENANT_MOVED: &str = "The AI bot moved to another tenant.";

pub(crate) fn pg_err(error: tokio_postgres::Error) -> ChatError {
    ChatError::Backend(Error::from(error))
}

pub(crate) fn db_err(error: impl Into<Error>) -> ChatError {
    ChatError::Backend(error.into())
}

/// Normalizes a connection `@handle` by trimming whitespace, stripping leading
/// `@` characters, and lowercasing ASCII characters.
pub(crate) fn normalize_handle(raw: &str) -> String {
    raw.trim().trim_start_matches('@').to_ascii_lowercase()
}

/// Validates a connection `@handle`: 1..=63 ASCII lowercase alphanumerics, `-`, `_`,
/// starting with an ASCII lowercase letter or digit.
pub(crate) fn valid_handle(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=63).contains(&bytes.len())
        && matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9')
        && bytes
            .iter()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
}

/// Converts a display name into a base handle slug.
pub(crate) fn slugify_handle(name: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !out.is_empty() && !last_dash {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 55 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        "ai-app".to_owned()
    } else {
        trimmed
    }
}

/// Allocates a unique handle for a live connection of `(tenant, user, identity)`.
pub(crate) async fn allocate_handle_in(
    sql: &Transaction<'_>,
    tenant: i64,
    user: i64,
    identity: Option<i64>,
    name: &str,
) -> Result<String> {
    let base = slugify_handle(name);
    let existing: BTreeSet<String> = if let Some(identity) = identity {
        sql.query(
            "SELECT handle FROM core_agent_connections \
             WHERE revoked_at IS NULL AND handle IS NOT NULL \
               AND ((tenant_id=$1 AND user_id=$2) OR identity_id=$3)",
            &[&tenant, &user, &identity],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect()
    } else {
        sql.query(
            "SELECT handle FROM core_agent_connections \
             WHERE revoked_at IS NULL AND handle IS NOT NULL \
               AND tenant_id=$1 AND user_id=$2",
            &[&tenant, &user],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect()
    };
    if !existing.contains(&base) {
        return Ok(base);
    }
    for n in 2..=1000 {
        let candidate = format!("{base}-{n}");
        if candidate.len() <= 63 && !existing.contains(&candidate) {
            return Ok(candidate);
        }
    }
    Ok(format!("app-{}", &random_hex_id()[..8]))
}

/// Bytes of `text` that belong to the handle following an `@`.
fn handle_len(text: &str) -> usize {
    text.find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .unwrap_or(text.len())
}

/// Title of a conversation started from its first message: drop one leading
/// `@handle` and a following `:` or `,`, collapse whitespace, and keep at most
/// [`MAX_TITLE_CHARS`].
pub(crate) fn conversation_title_from_message(body: &str) -> String {
    let trimmed = body.trim();
    let rest = if let Some(after_at) = trimmed.strip_prefix('@') {
        let handle_end = handle_len(after_at);
        let handle = after_at[..handle_end].to_ascii_lowercase();
        if valid_handle(&handle) {
            after_at[handle_end..]
                .trim_start_matches([':', ','])
                .trim_start()
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    let collapsed = rest.split_whitespace().collect::<Vec<_>>().join(" ");
    let title: String = collapsed.chars().take(MAX_TITLE_CHARS).collect();
    if title.is_empty() {
        "New conversation".to_owned()
    } else {
        title
    }
}

fn ambiguous_handle(handle: &str) -> ChatError {
    ChatError::Invalid {
        field: "message".into(),
        message: format!(
            "Two of your AI bots use @{handle}. Rename one of them on AI Connect, then send again."
        ),
    }
}

fn addressed_app<'a>(
    apps: &'a [AddressableApp],
    handle: &str,
) -> std::result::Result<&'a AddressableApp, ChatError> {
    let mut found = apps.iter().filter(|app| app.handle == handle);
    match (found.next(), found.next()) {
        (Some(_), Some(_)) => Err(ambiguous_handle(handle)),
        (Some(app), None) => Ok(app),
        (None, _) => Err(ChatError::Invalid {
            field: "message".into(),
            message: format!("@{handle} is not one of your switched-on AI bots in this tenant."),
        }),
    }
}

pub(crate) fn random_hex_id() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::fill(&mut bytes);
    let mut out = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Extracts distinct `@handle` mentions from message text.
/// Ignores email-like patterns where `@` is preceded by an ASCII alphanumeric or `_`.
pub fn extract_mentions(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let preceded_by_word = i > 0
                && (bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_'
                    || bytes[i - 1] == b'.');
            if !preceded_by_word {
                let start = i + 1;
                let end = start + handle_len(&text[start..]);
                if end > start {
                    let handle = text[start..end].to_ascii_lowercase();
                    if valid_handle(&handle) && seen.insert(handle.clone()) {
                        found.push(handle);
                    }
                    i = end;
                    continue;
                }
            }
        }
        i += 1;
    }
    found
}

fn tenant_off() -> ChatError {
    ChatError::Refusal(ChatRefusal::new(403, "ai_tenant_off", REASON_TENANT_OFF))
}

fn no_longer_on(handle: &str) -> ChatError {
    ChatError::Invalid {
        field: "message".into(),
        message: format!("@{handle} is no longer switched on."),
    }
}

/// The trimmed text of a staff message and the handles it mentions.
fn staff_message(body: &str) -> std::result::Result<(&str, Vec<String>), ChatError> {
    let trimmed = body.trim();
    let message = if trimmed.is_empty() {
        "Write a message before sending.".to_owned()
    } else if trimmed.chars().count() > MAX_MESSAGE_CHARS {
        format!("Messages are limited to {MAX_MESSAGE_CHARS} characters.")
    } else {
        return Ok((trimmed, extract_mentions(trimmed)));
    };
    Err(ChatError::Invalid {
        field: "message".into(),
        message,
    })
}

/// A switched-on AI app the current staff person can address in the current tenant.
#[derive(Clone, Debug)]
pub struct AddressableApp {
    pub connection_id: i64,
    pub handle: String,
    pub label: String,
    /// When this app last called `chat_next`, if it ever has.
    pub heard_at: Option<SystemTime>,
    /// An open or recent `chat_next` poll, from [`chat_app_listening`].
    pub listening: bool,
    /// Staff messages queued for this app that it has not collected yet.
    pub waiting: i64,
    /// Delivered messages awaiting a reply for at least a minute.
    pub overdue: i64,
    /// Next unanswered message to become overdue.
    pub overdue_at: Option<SystemTime>,
    /// Whether this connection has a push webhook URL and secret configured.
    pub has_push: bool,
    /// Optional deep link configured for opening this AI app directly.
    pub app_url: Option<String>,
    /// How the page offers to open this app when it is not using push.
    pub(crate) wake: crate::chat_wake::Wake,
    /// The portable identity of an app working in another of the person's
    /// tenants: sending to it moves it here first. `None` when it works here.
    pub(crate) moves_from_elsewhere: Option<i64>,
}

/// Summary row for `/ai/chat` (FlexTable).
#[derive(Clone, Debug)]
pub struct ConversationSummary {
    pub id: String,
    pub title: String,
    pub last_app_handle: Option<String>,
    pub last_app_label: Option<String>,
    pub message_count: i64,
    pub last_status: Option<String>,
    pub created_at: SystemTime,
    pub updated_at: SystemTime,
}

/// Conversation header for `/ai/chat/{id}`.
#[derive(Clone, Debug)]
pub struct ConversationDetail {
    pub id: String,
    pub title: String,
    pub default_app: Option<AddressableApp>,
    pub created_at: SystemTime,
    pub updated_at: SystemTime,
}

/// One message in a conversation thread.
#[derive(Clone, Debug)]
pub struct ChatMessage {
    pub seq: i64,
    pub id: String,
    pub conversation_id: String,
    pub direction: String,
    pub connection_id: i64,
    pub app_handle: String,
    pub app_label: String,
    pub in_reply_to_id: Option<String>,
    pub body: String,
    pub status: String,
    pub failure_reason: Option<String>,
    pub delivery_count: i32,
    pub created_at: SystemTime,
    /// The record this message is about.
    pub about: Option<Reference>,
}

/// A staff message to send. It carries the page the person has open unless
/// they left that page out.
#[derive(Clone, Copy, Debug)]
pub struct Outgoing<'a> {
    pub body: &'a str,
    pub with_page: bool,
    /// Sent from the chat tile of a workspace, so the page is the one beside it.
    pub framed: bool,
}

impl<'a, T: AsRef<str> + ?Sized> From<&'a T> for Outgoing<'a> {
    fn from(body: &'a T) -> Self {
        Self {
            body: body.as_ref(),
            with_page: true,
            framed: false,
        }
    }
}

/// Reads [`ChatMessage`] rows for [`message_page`].
pub(crate) const MESSAGES: &str =
    "SELECT m.seq, m.id, m.conversation_id, m.direction, m.connection_id, \
            COALESCE(c.handle, ''), COALESCE(c.display_label, c.agent_id), \
            m.in_reply_to_id, m.body, m.status, m.failure_reason, \
            m.delivery_count, m.created_at, m.about_kind, m.about_id \
     FROM core_agent_chat_messages m \
     JOIN core_agent_connections c ON c.id = m.connection_id";

/// One page of messages, oldest first, from rows read newest first with one
/// row more than [`THREAD_PAGE_SIZE`], and whether older messages remain.
pub(crate) fn message_page(rows: Vec<tokio_postgres::Row>) -> (Vec<ChatMessage>, bool) {
    let has_older = rows.len() as i64 > THREAD_PAGE_SIZE;
    let mut messages: Vec<ChatMessage> = rows
        .into_iter()
        .take(THREAD_PAGE_SIZE as usize)
        .map(|r| ChatMessage {
            seq: r.get(0),
            id: r.get(1),
            conversation_id: r.get(2),
            direction: r.get(3),
            connection_id: r.get(4),
            app_handle: r.get(5),
            app_label: r.get(6),
            in_reply_to_id: r.get(7),
            body: r.get(8),
            status: r.get(9),
            failure_reason: r.get(10),
            delivery_count: r.get(11),
            created_at: r.get(12),
            about: r
                .get::<_, Option<String>>(13)
                .zip(r.get(14))
                .map(|(kind, id)| Reference { kind, id }),
        })
        .collect();
    messages.reverse();
    (messages, has_older)
}

pub(crate) enum Thread<'a> {
    Existing(&'a str),
    New(&'a str),
}

pub(crate) struct Destination<'a> {
    pub connection_id: i64,
    pub handle: &'a str,
    pub label: &'a str,
}

impl<'a> From<&'a AddressableApp> for Destination<'a> {
    fn from(app: &'a AddressableApp) -> Self {
        Self {
            connection_id: app.connection_id,
            handle: &app.handle,
            label: &app.label,
        }
    }
}

impl AgentAccess {
    /// Live-page subscription for chat updates (new messages, delivery status changes).
    pub fn subscribe_chat(&self) -> bilibi_ui::page::Subscription {
        self.ensure_session_bridge();
        bilibi_ui::page::Subscription {
            receiver: self.chat_changes.subscribe(),
        }
    }

    /// Returns whether another live connection of the same account or portable
    /// identity already holds `handle`.
    pub(crate) async fn handle_taken_on(
        &self,
        client: &impl tokio_postgres::GenericClient,
        connection_id: i64,
        conn_tenant: i64,
        conn_user: i64,
        conn_identity: Option<i64>,
        handle: &str,
    ) -> Result<bool> {
        let taken = if let Some(identity) = conn_identity {
            client
                .query_opt(
                    "SELECT 1 FROM core_agent_connections \
                     WHERE id<>$1 AND revoked_at IS NULL AND handle=$2 \
                       AND ((tenant_id=$3 AND user_id=$4) OR identity_id=$5)",
                    &[&connection_id, &handle, &conn_tenant, &conn_user, &identity],
                )
                .await?
                .is_some()
        } else {
            client
                .query_opt(
                    "SELECT 1 FROM core_agent_connections \
                     WHERE id<>$1 AND revoked_at IS NULL AND handle=$2 \
                       AND tenant_id=$3 AND user_id=$4",
                    &[&connection_id, &handle, &conn_tenant, &conn_user],
                )
                .await?
                .is_some()
        };
        Ok(taken)
    }

    /// Updates a live connection's `@handle` inside the caller's mutation
    /// transaction, checking uniqueness across the owner's live connections,
    /// recording the audit change, and notifying AI Connect and AI Chat live.
    pub(crate) async fn rename_handle_in(
        &self,
        tx: &mut bilibi_database::MutationTransaction<'_>,
        connection: &crate::Connection,
        expected: Option<&str>,
        raw_handle: &str,
    ) -> std::result::Result<Option<String>, OAuthError> {
        let handle = normalize_handle(raw_handle);
        if !valid_handle(&handle) {
            return Err(OAuthError::InvalidRequest);
        }
        let (id, conn_tenant, conn_user, conn_identity) = (
            connection.id,
            connection.tenant,
            connection.user,
            connection.identity,
        );
        let old: String = tx
            .sql()
            .query_opt(
                "SELECT COALESCE(handle,'') \
                 FROM core_agent_connections \
                 WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND revoked_at IS NULL FOR UPDATE",
                &[&id, &conn_tenant, &conn_user],
            )
            .await?
            .ok_or(OAuthError::NotFound)?
            .get(0);
        if expected.is_some_and(|exp| !exp.is_empty() && exp != old) {
            return Ok(Some(old));
        }
        if self
            .handle_taken_on(tx.sql(), id, conn_tenant, conn_user, conn_identity, &handle)
            .await?
        {
            return Err(OAuthError::HandleTaken);
        }
        let new_handle = handle.clone();
        let old_for_audit = old.clone();
        match tx
            .mutate(move |sql| {
                Box::pin(async move {
                    if let Err(err) = sql
                        .execute(
                            "UPDATE core_agent_connections SET handle=$2, updated_at=now() \
                             WHERE id=$1 AND tenant_id=$3 AND user_id=$4",
                            &[&id, &new_handle, &conn_tenant, &conn_user],
                        )
                        .await
                    {
                        if err.code() == Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION) {
                            return Err(Error::Conflict);
                        }
                        return Err(err.into());
                    }
                    Ok((
                        (),
                        vec![Change {
                            kind: "agent_connection".into(),
                            id,
                            old: json!({"handle": old_for_audit}),
                            new: json!({"handle": new_handle}),
                        }],
                    ))
                })
            })
            .await
        {
            Ok(()) => {}
            Err(Error::Conflict) => return Err(OAuthError::HandleTaken),
            Err(error) => return Err(error.into()),
        }
        let recipients = self
            .connection_owner_recipients(tx.sql(), conn_tenant, conn_user, conn_identity)
            .await?;
        let connections = self.connections.clone();
        let chat_changes = self.chat_changes.clone();
        tx.after_commit(move || {
            for (tenant, user) in recipients {
                let change = bilibi_ui::page::Change {
                    tenant,
                    user: Some(user),
                };
                let _ = connections.send(change.clone());
                let _ = chat_changes.send(change);
            }
        });
        Ok(None)
    }

    /// Renames a live connection's `@handle` from `/settings/ai-connections`.
    pub async fn rename_handle(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        expected: Option<&str>,
        raw_handle: &str,
    ) -> std::result::Result<Option<String>, OAuthError> {
        self_service(scope)?;
        let handle = normalize_handle(raw_handle);
        if !valid_handle(&handle) {
            return Err(OAuthError::InvalidRequest);
        }
        let client = db.get_mut().await?;
        let owner = self.viewer_connections_owner(&**client, scope).await?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("agent_access.connection.rename_handle"),
            )
            .await?;
        let connection = match self.connection(tx.sql(), id, true).await {
            Ok(connection) if connection.live => connection,
            Ok(_) | Err(OAuthError::InvalidGrant) => {
                tx.rollback().await?;
                return Err(OAuthError::NotFound);
            }
            Err(error) => {
                tx.rollback().await?;
                return Err(error);
            }
        };
        if !owner.owns_connection(connection.tenant, connection.user, connection.identity) {
            tx.rollback().await?;
            return Err(OAuthError::AccessDenied);
        }
        let conflict = match self
            .rename_handle_in(&mut tx, &connection, expected, &handle)
            .await
        {
            Ok(conflict) => conflict,
            Err(error) => {
                tx.rollback().await?;
                return Err(error);
            }
        };
        if conflict.is_some() {
            tx.rollback().await?;
        } else {
            tx.commit().await?;
        }
        Ok(conflict)
    }

    /// Returns the signed-in person's own switched-on AI apps they can chat
    /// with in `scope.tenant()`, verified through the `Sessions` facade, for
    /// `@` autocomplete in the Chat composer: every app working here, and
    /// every portable app of the same sign-in working in another of their
    /// tenants (sending moves it here, see [`AgentAccess::move_here_in`]).
    pub async fn addressable_chat_apps(
        &self,
        db: &Db,
        scope: &Scope,
    ) -> std::result::Result<Vec<AddressableApp>, OAuthError> {
        self_service(scope)?;
        let client = db.get().await?;
        if !tenant_switch::is_enabled(&**client, &self.settings, scope.tenant()).await? {
            return Ok(Vec::new());
        }
        let owner = self.viewer_connections_owner(&**client, scope).await?;
        // `$3` is NULL for a company sign-in, which reaches only the apps
        // of this account working here.
        let rows = client
            .query(
                "SELECT c.id, c.handle, COALESCE(c.display_label, c.agent_id), \
                        c.enabled_session_id, c.tenant_id, c.user_id, c.identity_id, \
                        c.chat_heard_at, c.agent_id, \
                        (SELECT count(*) FROM core_agent_chat_messages m \
                          WHERE m.connection_id = c.id AND m.tenant_id = $1 \
                            AND m.user_id = $2 AND m.direction = 'staff' \
                            AND m.status = 'queued' AND m.erased_at IS NULL), \
                        COALESCE(c.acting_tenant_id, c.tenant_id) = $1 \
                          AND COALESCE(c.acting_user_id, c.user_id) = $2, \
                        c.chat_push_url IS NOT NULL AND c.chat_push_secret IS NOT NULL AND c.chat_push_last_error IS NULL, \
                        c.chat_app_url, \
                        (SELECT count(*) FROM core_agent_chat_messages m WHERE m.connection_id=c.id AND m.tenant_id=$1 AND m.user_id=$2 AND m.direction='staff' AND m.status='delivered' AND m.erased_at IS NULL AND m.delivered_at <= now() - interval '1 minute'), \
                        (SELECT min(m.delivered_at + interval '1 minute') FROM core_agent_chat_messages m WHERE m.connection_id=c.id AND m.tenant_id=$1 AND m.user_id=$2 AND m.direction='staff' AND m.status='delivered' AND m.erased_at IS NULL AND m.delivered_at > now() - interval '1 minute') \
                 FROM core_agent_connections c \
                 WHERE c.revoked_at IS NULL \
                   AND c.handle IS NOT NULL \
                   AND c.enabled_session_id IS NOT NULL \
                   AND ((c.tenant_id = $1 AND c.user_id = $2 \
                         AND COALESCE(c.acting_tenant_id, c.tenant_id) = $1 \
                         AND COALESCE(c.acting_user_id, c.user_id) = $2) \
                        OR ($3::bigint IS NOT NULL AND c.identity_id = $3)) \
                 ORDER BY lower(c.handle), c.id",
                &[&scope.tenant(), &scope.user(), &owner.portable_identity()],
            )
            .await?;
        let mut apps = Vec::with_capacity(rows.len());
        for row in rows {
            let id: i64 = row.get(0);
            let handle: String = row.get(1);
            let label: String = row.get(2);
            let session_id: String = row.get(3);
            let conn_tenant: i64 = row.get(4);
            let conn_user: i64 = row.get(5);
            let conn_identity: Option<i64> = row.get(6);
            let heard_at: Option<SystemTime> = row.get(7);
            let agent_id: String = row.get(8);
            let waiting: i64 = row.get(9);
            let here: bool = row.get(10);
            let has_push: bool = row.get(11);
            let app_url: Option<String> = row.get(12);
            if !self
                .holder_live(
                    &**client,
                    conn_tenant,
                    conn_user,
                    conn_identity,
                    &session_id,
                )
                .await?
            {
                continue;
            }
            let now = SystemTime::now();
            apps.push(AddressableApp {
                connection_id: id,
                handle,
                label,
                listening: chat_app_listening(heard_at, now),
                heard_at,
                waiting,
                overdue: row.get(13),
                overdue_at: row.get(14),
                has_push,
                app_url,
                wake: crate::chat_wake::Wake::of(&agent_id),
                moves_from_elsewhere: if here { None } else { conn_identity },
            });
        }
        Ok(apps)
    }

    /// Lists the signed-in person's conversations in `scope.tenant()`.
    pub async fn list_conversations(
        &self,
        db: &Db,
        scope: &Scope,
        search: &str,
        limit: i64,
        offset: i64,
    ) -> std::result::Result<(Vec<ConversationSummary>, i64), OAuthError> {
        self_service(scope)?;
        let client = db.get().await?;
        let pattern = bilibi_database::like_contains(search.trim());
        let total: i64 = client
            .query_one(
                "SELECT count(*) FROM core_agent_chat_conversations \
                 WHERE tenant_id=$1 AND user_id=$2 AND ($3='' OR title ILIKE $4 ESCAPE '\\')",
                &[&scope.tenant(), &scope.user(), &search.trim(), &pattern],
            )
            .await?
            .get(0);
        let rows = client
            .query(
                "SELECT c.id, c.title, \
                        conn.handle, COALESCE(conn.display_label, conn.agent_id), \
                        (SELECT count(*) FROM core_agent_chat_messages m WHERE m.tenant_id=c.tenant_id AND m.conversation_id=c.id AND m.erased_at IS NULL), \
                        (SELECT m.status FROM core_agent_chat_messages m WHERE m.tenant_id=c.tenant_id AND m.conversation_id=c.id AND m.direction='staff' AND m.erased_at IS NULL ORDER BY m.seq DESC LIMIT 1), \
                        c.created_at, c.updated_at \
                 FROM core_agent_chat_conversations c \
                 LEFT JOIN core_agent_connections conn ON conn.id = c.last_replied_connection_id \
                 WHERE c.tenant_id=$1 AND c.user_id=$2 AND ($3='' OR c.title ILIKE $4 ESCAPE '\\') \
                 ORDER BY c.updated_at DESC, c.id DESC \
                 LIMIT $5 OFFSET $6",
                &[
                    &scope.tenant(),
                    &scope.user(),
                    &search.trim(),
                    &pattern,
                    &limit.clamp(1, 100),
                    &offset.max(0),
                ],
            )
            .await?;
        let items = rows
            .into_iter()
            .map(|row| ConversationSummary {
                id: row.get(0),
                title: row.get(1),
                last_app_handle: row.get(2),
                last_app_label: row.get(3),
                message_count: row.get(4),
                last_status: row.get(5),
                created_at: row.get(6),
                updated_at: row.get(7),
            })
            .collect();
        Ok((items, total))
    }

    /// Starts a conversation from its first `@handle` message. The title comes
    /// from that message. Create and the first send share one transaction.
    pub async fn start_conversation(
        &self,
        db: &mut Db,
        scope: &Scope,
        body: impl Into<Outgoing<'_>>,
    ) -> std::result::Result<String, ChatError> {
        if self_service(scope).is_err() {
            return Err(ChatError::Forbidden);
        }
        let outgoing = body.into();
        let body = outgoing.body;
        let (trimmed, mentions) = staff_message(body)?;
        let [handle] = mentions.as_slice() else {
            return Err(ChatError::Invalid {
                field: "message".into(),
                message: "Address one AI bot with @handle to start a conversation.".into(),
            });
        };
        let addressable =
            self.addressable_chat_apps(db, scope)
                .await
                .map_err(|error| match error {
                    OAuthError::Other(err) => ChatError::Backend(err),
                    _ => ChatError::Forbidden,
                })?;
        let session = self.move_session(db, scope, &addressable).await?;
        let client = db.get_mut().await.map_err(db_err)?;
        let mut tx = self
            .begin_send(client, scope, "agent_chat.conversation.start")
            .await?;
        let target = addressed_app(&addressable, handle)?;
        let moved = self
            .bring_here(&mut tx, scope, target, session.as_deref())
            .await?;
        let message = self
            .insert_staff_message(
                &mut tx,
                scope,
                Thread::New(trimmed),
                target.into(),
                Outgoing {
                    body: trimmed,
                    ..outgoing
                },
                None,
            )
            .await?;
        tx.commit().await?;
        if let Some(moved) = moved {
            self.finish_move(db, moved).await;
        }
        Ok(message.conversation_id)
    }

    /// Loads one conversation and a bounded page of its messages for the owning
    /// staff person (refusing impersonation, delegation, and setup operators).
    /// Returns `(detail, messages_in_chronological_order, has_older)`.
    pub async fn get_conversation(
        &self,
        db: &mut Db,
        scope: &Scope,
        conversation_id: &str,
        before_seq: Option<i64>,
    ) -> std::result::Result<(ConversationDetail, Vec<ChatMessage>, bool), OAuthError> {
        self_service(scope)?;
        if !valid_chat_id(conversation_id) {
            return Err(OAuthError::NotFound);
        }
        let client = db.get().await?;
        let row = client
            .query_opt(
                "SELECT id, title, last_replied_connection_id, created_at, updated_at \
                 FROM core_agent_chat_conversations \
                 WHERE id=$1 AND tenant_id=$2 AND user_id=$3",
                &[&conversation_id, &scope.tenant(), &scope.user()],
            )
            .await?
            .ok_or(OAuthError::NotFound)?;
        let last_replied: Option<i64> = row.get(2);
        let default_app = if let Some(conn_id) = last_replied {
            self.addressable_chat_apps(db, scope)
                .await
                .ok()
                .and_then(|apps| apps.into_iter().find(|app| app.connection_id == conn_id))
        } else {
            None
        };
        let detail = ConversationDetail {
            id: row.get(0),
            title: row.get(1),
            default_app,
            created_at: row.get(3),
            updated_at: row.get(4),
        };
        let rows = client
            .query(
                &format!(
                    "{MESSAGES} WHERE m.conversation_id=$1 AND m.tenant_id=$2 AND m.user_id=$3 \
                       AND ($4::bigint IS NULL OR m.seq < $4) \
                     ORDER BY m.seq DESC LIMIT $5"
                ),
                &[
                    &conversation_id,
                    &scope.tenant(),
                    &scope.user(),
                    &before_seq,
                    &(THREAD_PAGE_SIZE + 1),
                ],
            )
            .await?;
        let (messages, has_older) = message_page(rows);
        Ok((detail, messages, has_older))
    }

    /// Sends a staff chat message in `conversation_id`, routing to the single
    /// `@handle` mentioned (or the app that last replied when no `@` is present).
    /// Refuses impersonating sessions, tenant-off state, unknown/off apps, and
    /// queue-depth overflow. Keeps message text out of audit.
    pub async fn send_chat_message(
        &self,
        db: &mut Db,
        scope: &Scope,
        conversation_id: &str,
        body: impl Into<Outgoing<'_>>,
    ) -> std::result::Result<ChatMessage, ChatError> {
        if self_service(scope).is_err() {
            return Err(ChatError::Forbidden);
        }
        let outgoing = body.into();
        let body = outgoing.body;
        if !valid_chat_id(conversation_id) {
            return Err(ChatError::NotFound);
        }
        let (trimmed, mentions) = staff_message(body)?;
        if mentions.len() > 1 {
            return Err(ChatError::Invalid {
                field: "message".into(),
                message: "Address one AI bot per message.".into(),
            });
        }
        let addressable =
            self.addressable_chat_apps(db, scope)
                .await
                .map_err(|error| match error {
                    OAuthError::Other(err) => ChatError::Backend(err),
                    _ => ChatError::Forbidden,
                })?;
        let session = self.move_session(db, scope, &addressable).await?;
        let client = db.get_mut().await.map_err(db_err)?;
        let mut tx = self
            .begin_send(client, scope, "agent_chat.message.send")
            .await?;
        let conv_row = tx
            .sql()
            .query_opt(
                "SELECT last_replied_connection_id FROM core_agent_chat_conversations \
                 WHERE id=$1 AND tenant_id=$2 AND user_id=$3 FOR UPDATE",
                &[&conversation_id, &scope.tenant(), &scope.user()],
            )
            .await
            .map_err(pg_err)?
            .ok_or(ChatError::NotFound)?;
        let last_replied: Option<i64> = conv_row.get(0);
        let target = if let Some(handle) = mentions.first() {
            addressed_app(&addressable, handle)?
        } else if let Some(conn_id) = last_replied {
            match addressable.iter().find(|app| app.connection_id == conn_id) {
                Some(app) => app,
                None => {
                    return Err(ChatError::Invalid {
                        field: "message".into(),
                        message: "The last app is off in this tenant, so mention another bot with @handle.".into(),
                    });
                }
            }
        } else {
            return Err(ChatError::Invalid {
                field: "message".into(),
                message: "Address one of your switched-on AI bots with @handle.".into(),
            });
        };
        let moved = self
            .bring_here(&mut tx, scope, target, session.as_deref())
            .await?;
        let message = self
            .insert_staff_message(
                &mut tx,
                scope,
                Thread::Existing(conversation_id),
                target.into(),
                Outgoing {
                    body: trimmed,
                    ..outgoing
                },
                None,
            )
            .await?;
        tx.commit().await?;
        if let Some(moved) = moved {
            self.finish_move(db, moved).await;
        }
        Ok(message)
    }

    /// The browser session that becomes the holder of an app this send moves
    /// here; `None` when every addressable app already works here.
    async fn move_session(
        &self,
        db: &Db,
        scope: &Scope,
        apps: &[AddressableApp],
    ) -> std::result::Result<Option<String>, ChatError> {
        if apps.iter().all(|app| app.moves_from_elsewhere.is_none()) {
            return Ok(None);
        }
        let client = db.get().await.map_err(db_err)?;
        let session = self
            .sessions
            .client(&**client, scope)
            .await
            .map_err(ChatError::Backend)?;
        Ok(Some(session.id))
    }

    /// Moves `target` into this tenant inside the send transaction when it
    /// works in another of the person's tenants, so the message reaches it
    /// here (the bot's next `chat_next` answer names this tenant).
    async fn bring_here(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        target: &AddressableApp,
        session: Option<&str>,
    ) -> std::result::Result<Option<crate::portable::TenantMove>, ChatError> {
        let (Some(identity), Some(session)) = (target.moves_from_elsewhere, session) else {
            return Ok(None);
        };
        match self
            .move_here_in(tx, scope, identity, target.connection_id, session)
            .await
        {
            Ok(moved) => Ok(moved),
            Err(Error::NotFound) => Err(no_longer_on(&target.handle)),
            Err(error) => Err(ChatError::Backend(error)),
        }
    }

    /// Opens a send transaction: capability, then the tenant switch under the
    /// shared lock. Turning AI Connect off takes the exclusive lock first, then
    /// the open messages, so the lock comes before any chat row.
    async fn begin_send<'c>(
        &self,
        client: &'c mut tokio_postgres::Client,
        scope: &Scope,
        operation: &'static str,
    ) -> std::result::Result<MutationTransaction<'c>, ChatError> {
        let tx = self
            .mutations
            .begin(client, scope.mutation_context(operation))
            .await
            .map_err(ChatError::Backend)?;
        bilibi_authz::authorize_key(tx.sql(), scope, crate::contributions::CHAT_VIEW)
            .await
            .map_err(|error| match error {
                Error::Forbidden => ChatError::Forbidden,
                other => ChatError::Backend(other),
            })?;
        self.settings
            .lock_tenant_override_shared(tx.sql(), scope.tenant(), tenant_switch::TENANT_AI_ENABLED)
            .await
            .map_err(ChatError::Backend)?;
        if !tenant_switch::is_enabled(tx.sql(), &self.settings, scope.tenant())
            .await
            .map_err(ChatError::Backend)?
        {
            return Err(tenant_off());
        }
        Ok(tx)
    }

    async fn new_chat(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        body: &str,
    ) -> std::result::Result<String, ChatError> {
        let (tenant, user) = (scope.tenant(), scope.user());
        let conv_id = random_hex_id();
        let title = conversation_title_from_message(body);
        let conv_for_mut = conv_id.clone();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let seq: i64 = sql
                    .query_one(
                        "INSERT INTO core_agent_chat_conversations(id, tenant_id, user_id, title, title_derived) \
                         VALUES($1, $2, $3, $4, true) RETURNING seq",
                        &[&conv_for_mut, &tenant, &user, &title],
                    )
                    .await?
                    .get(0);
                Ok((
                    (),
                    vec![Change {
                        kind: "agent_chat_conversation".into(),
                        id: seq,
                        old: Value::Null,
                        new: json!({"conversation_id": conv_for_mut}),
                    }],
                ))
            })
        })
        .await?;
        Ok(conv_id)
    }

    async fn reserve_conversation_slot(
        &self,
        sql: &Transaction<'_>,
        tenant: i64,
        user: i64,
    ) -> std::result::Result<(), ChatError> {
        let key = format!("agent_chat.conversations:{tenant}:{user}");
        sql.query_opt(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            &[&key],
        )
        .await
        .map_err(pg_err)?;
        let limit = self
            .settings
            .get_tenant(sql, tenant, CHAT_MAX_CONVERSATIONS)
            .await
            .map_err(ChatError::Backend)?
            .as_i64()
            .unwrap_or(100)
            .clamp(1, 10_000);
        let count: i64 = sql
            .query_one(
                "SELECT count(*) FROM core_agent_chat_conversations WHERE tenant_id=$1 AND user_id=$2",
                &[&tenant, &user],
            )
            .await
            .map_err(pg_err)?
            .get(0);
        if count >= limit {
            return Err(ChatError::Invalid {
                field: "message".into(),
                message: format!(
                    "You have reached the limit of {limit} conversations. Open one you already have and send your message there, or ask your administrator to raise \"AI chat conversations per person\"."
                ),
            });
        }
        Ok(())
    }

    pub(crate) async fn chat_queue_limit(
        &self,
        sql: &dyn bilibi_tenancy::ProofClient,
        tenant: i64,
    ) -> Result<i64> {
        Ok(self
            .settings
            .get_tenant(sql, tenant, CHAT_MAX_QUEUED)
            .await?
            .as_i64()
            .unwrap_or(50)
            .clamp(1, 1000))
    }

    /// Rechecks `target` and its queue depth under lock, opens a new thread if
    /// requested, and queues the staff message in the caller's send transaction.
    pub(crate) async fn insert_staff_message(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        thread: Thread<'_>,
        target: Destination<'_>,
        Outgoing {
            body,
            with_page,
            framed,
        }: Outgoing<'_>,
        execution: Option<&bilibi_queue::Execution>,
    ) -> std::result::Result<ChatMessage, ChatError> {
        let tenant = scope.tenant();
        let user = scope.user();
        // Recheck connection is still live, on (via Sessions facade), and working in this tenant under lock.
        let conn_row = tx
            .sql()
            .query_opt(
                "SELECT c.enabled_session_id, c.tenant_id, c.user_id, c.identity_id, \
                        c.chat_push_url IS NOT NULL AND c.chat_push_secret IS NOT NULL \
                 FROM core_agent_connections c \
                 WHERE c.id=$1 AND c.revoked_at IS NULL \
                   AND COALESCE(c.acting_tenant_id, c.tenant_id)=$2 \
                   AND COALESCE(c.acting_user_id, c.user_id)=$3 \
                 FOR SHARE OF c",
                &[&target.connection_id, &tenant, &user],
            )
            .await
            .map_err(pg_err)?;
        let (conn_ok, push_enabled) = match conn_row {
            Some(row) => {
                let enabled_session: Option<String> = row.get(0);
                let conn_tenant: i64 = row.get(1);
                let conn_user: i64 = row.get(2);
                let conn_identity: Option<i64> = row.get(3);
                let has_push: bool = row.get(4);
                let ok = match enabled_session.as_deref() {
                    Some(session_id) => self
                        .holder_live(tx.sql(), conn_tenant, conn_user, conn_identity, session_id)
                        .await
                        .map_err(db_err)?,
                    None => false,
                };
                (ok, has_push)
            }
            None => (false, false),
        };
        if !conn_ok {
            return Err(no_longer_on(target.handle));
        }
        let max_queued = self.chat_queue_limit(tx.sql(), tenant).await?;
        let queued_count: i64 = tx
            .sql()
            .query_one(
                "SELECT count(*) FROM core_agent_chat_messages \
                 WHERE connection_id=$1 AND tenant_id=$2 AND direction='staff' \
                   AND status IN ('queued','delivered') AND erased_at IS NULL",
                &[&target.connection_id, &tenant],
            )
            .await
            .map_err(pg_err)?
            .get(0);
        if queued_count >= max_queued {
            return Err(ChatError::Refusal(ChatRefusal::new(
                429,
                "queue_full",
                format!(
                    "@{} already has {max_queued} waiting messages. Wait for it to collect them before sending more.",
                    target.handle
                ),
            )));
        }
        let scheduled = execution.is_some();
        let page = if scheduled || !with_page {
            None
        } else {
            self.capture_page_context(tx.sql(), scope, framed)
                .await
                .ok()
                .flatten()
        };
        let about = page
            .as_ref()
            .and_then(|page| page.record_kind.clone().zip(page.record_id.clone()))
            .map(|(kind, id)| Reference { kind, id });
        let page_context = page.and_then(|page| serde_json::to_value(page).ok());
        let msg_id = random_hex_id();
        // A full queue must not consume a conversation slot for an unsent request.
        let conv_id = match thread {
            Thread::Existing(id) => id.to_owned(),
            Thread::New(title) => {
                self.reserve_conversation_slot(tx.sql(), tenant, user)
                    .await?;
                self.new_chat(tx, scope, title).await?
            }
        };
        let conn_id = target.connection_id;
        let char_count = body.chars().count();
        let body_owned = body.to_owned();
        let msg_id_for_mut = msg_id.clone();
        let conv_id_for_mut = conv_id.clone();
        let (about_kind, about_id) = about.clone().map(|r| (r.kind, r.id)).unzip();
        let (seq, created_at) = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql
                        .query_one(
                            "INSERT INTO core_agent_chat_messages \
                             (id, conversation_id, tenant_id, user_id, direction, connection_id, body, status, page_context, scheduled, about_kind, about_id) \
                             VALUES ($1, $2, $3, $4, 'staff', $5, $6, 'queued', $7, $8, $9, $10) \
                             RETURNING seq, created_at",
                            &[&msg_id_for_mut, &conv_id_for_mut, &tenant, &user, &conn_id, &body_owned, &page_context, &scheduled, &about_kind, &about_id],
                        )
                        .await?;
                    let seq: i64 = row.get(0);
                    let created_at: SystemTime = row.get(1);
                    sql.execute(
                        "UPDATE core_agent_chat_conversations SET updated_at=now() WHERE id=$1 AND tenant_id=$2",
                        &[&conv_id_for_mut, &tenant],
                    )
                    .await?;
                    let payload = format!("conn:{conn_id}");
                    sql.execute("SELECT pg_notify($1, $2)", &[&CHAT_NOTIFY_CHANNEL, &payload])
                        .await?;
                    // Audit carries metadata only; message text and page context stay out of audit.
                    Ok((
                        (seq, created_at),
                        vec![Change {
                            kind: "agent_chat_message".into(),
                            id: seq,
                            old: Value::Null,
                            new: json!({
                                "message_id": msg_id_for_mut,
                                "conversation_id": conv_id_for_mut,
                                "direction": "staff",
                                "connection_id": conn_id,
                                "status": "queued",
                                "char_count": char_count,
                            }),
                        }],
                    ))
                })
            })
            .await?;
        if push_enabled {
            let args = json!({"message_seq":seq});
            let worker = crate::chat_push::PUSH_WORKER;
            if let Some(job) = execution {
                self.queue
                    .enqueue_next(tx, job, scope, worker, args)
                    .await?;
            } else {
                self.queue.enqueue_for(tx, scope, worker, args).await?;
            }
        }
        let chat_changes = self.chat_changes.clone();
        tx.after_commit(move || {
            let _ = chat_changes.send(bilibi_ui::page::Change {
                tenant,
                user: Some(user),
            });
        });
        Ok(ChatMessage {
            seq,
            id: msg_id,
            conversation_id: conv_id,
            direction: "staff".into(),
            connection_id: conn_id,
            app_handle: target.handle.to_owned(),
            app_label: target.label.to_owned(),
            in_reply_to_id: None,
            body: body.to_owned(),
            status: "queued".into(),
            failure_reason: None,
            delivery_count: 0,
            created_at,
            about,
        })
    }
}
