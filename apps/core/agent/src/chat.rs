//! Staff side of AI Chat (ADR 40): handles, conversations and sending, plus
//! the settings, limits and types the chat modules share.
//!
//! Staff write messages on `/ai/chat/{id}` addressing one of their own
//! switched-on AI apps with `@handle` (or omitting `@` to follow up with the
//! app that last replied). `chat_transport.rs` serves the apps and
//! `chat_shutoff.rs` fails messages that can no longer be delivered. Message
//! text stays out of audit and the exchange log; `chat_privacy.rs` registers
//! messages as a personal-data store with a tenant retention setting (default
//! 90 days).
use crate::{self_service, tenant_switch, AgentAccess, OAuthError};
use bilibi_agent_api::{valid_chat_id, ChatError, ChatRefusal};
use bilibi_database::{Change, Db, Error, Result};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{collections::BTreeSet, time::SystemTime};
use tokio_postgres::Transaction;

/// PostgreSQL LISTEN/NOTIFY channel for chat message delivery and shutoff wakes.
pub(crate) const CHAT_NOTIFY_CHANNEL: &str = "bilibi_agent_chat";
/// Tenant setting: days to retain chat messages before scheduled deletion (default 90).
pub const CHAT_RETENTION_DAYS: &str = "agent_chat.retention_days";
/// Tenant setting: maximum `chat_reply` calls per connection per minute (default 30).
pub const CHAT_REPLIES_PER_MINUTE: &str = "agent_chat.replies_per_minute";
/// Tenant setting: maximum queued + unacknowledged delivered messages per connection (default 50).
pub const CHAT_MAX_QUEUED: &str = "agent_chat.max_queued_per_connection";
/// Maximum plain-text length of a chat message in Unicode scalar values.
pub const MAX_MESSAGE_CHARS: usize = 4_000;
/// Maximum conversation title length in Unicode scalar values.
pub const MAX_TITLE_CHARS: usize = 200;
/// Conversations one person may have in one tenant. There is no delete, so the cap only blocks new ones.
pub const MAX_CONVERSATIONS_PER_PERSON: i64 = 100;
/// Number of messages loaded per page in a conversation thread.
const THREAD_PAGE_SIZE: i64 = 50;
/// Maximum replies an AI app may send to one staff message.
pub const MAX_REPLIES_PER_MESSAGE: i64 = 5;
pub(crate) const REASON_TENANT_OFF: &str = "An administrator turned AI Connect off in this tenant.";
pub(crate) const REASON_SWITCHED_OFF: &str = "The AI app was switched off.";
pub(crate) const REASON_REVOKED: &str = "The AI connection was revoked.";
pub(crate) const REASON_SESSION_ENDED: &str = "The browser session ended.";
pub(crate) const REASON_TENANT_MOVED: &str = "The AI app moved to another tenant.";

pub(crate) fn pg_err(error: tokio_postgres::Error) -> ChatError {
    ChatError::Backend(Error::from(error))
}

pub(crate) fn db_err(error: impl Into<Error>) -> ChatError {
    ChatError::Backend(error.into())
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
    let existing = handles_blocking(sql, tenant, user, identity, None).await?;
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

/// Live handles this person must not reuse: the account's own rows, the
/// portable identity's rows, and company rows on that identity's memberships.
/// The two unique indexes do not cover that cross-type clash.
async fn handles_blocking(
    sql: &Transaction<'_>,
    tenant: i64,
    user: i64,
    identity: Option<i64>,
    except_id: Option<i64>,
) -> Result<BTreeSet<String>> {
    let except = except_id.unwrap_or(0);
    Ok(sql
        .query(
            "SELECT handle FROM core_agent_connections c \
             WHERE c.revoked_at IS NULL AND c.handle IS NOT NULL AND c.id <> $4 AND ( \
               (c.tenant_id=$1 AND c.user_id=$2) \
               OR ($3::bigint IS NOT NULL AND c.identity_id=$3) \
               OR (c.identity_id IS NOT NULL AND c.identity_id = ( \
                     SELECT u.identity_id FROM users u \
                     WHERE u.tenant_id=$1 AND u.id=$2 AND u.deleted_at IS NULL)) \
               OR (c.identity_id IS NULL AND EXISTS ( \
                     SELECT 1 FROM users owner \
                     JOIN users other ON other.identity_id = owner.identity_id \
                     WHERE owner.tenant_id=$1 AND owner.id=$2 \
                       AND owner.identity_id IS NOT NULL \
                       AND other.tenant_id = c.tenant_id AND other.id = c.user_id \
                       AND other.deleted_at IS NULL)) \
             )",
            &[&tenant, &user, &identity, &except],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect())
}

/// Title of a conversation started from its first message: drop one leading
/// `@handle`, collapse whitespace, and keep at most [`MAX_TITLE_CHARS`].
pub(crate) fn conversation_title_from_message(body: &str) -> String {
    let trimmed = body.trim();
    let rest = if let Some(after_at) = trimmed.strip_prefix('@') {
        let handle_end = after_at.find(char::is_whitespace).unwrap_or(after_at.len());
        let handle = after_at[..handle_end].to_ascii_lowercase();
        if valid_handle(&handle) {
            after_at[handle_end..].trim_start()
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
            "Two of your AI apps use @{handle}. Rename one of them on AI Connect, then send again."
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
            message: format!("@{handle} is not one of your switched-on AI apps in this tenant."),
        }),
    }
}

async fn reserve_conversation_slot(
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
    let count: i64 = sql
        .query_one(
            "SELECT count(*) FROM core_agent_chat_conversations WHERE tenant_id=$1 AND user_id=$2",
            &[&tenant, &user],
        )
        .await
        .map_err(pg_err)?
        .get(0);
    if count >= MAX_CONVERSATIONS_PER_PERSON {
        return Err(ChatError::Invalid {
            field: "message".into(),
            message: format!(
                "You already have {MAX_CONVERSATIONS_PER_PERSON} conversations. You cannot start another."
            ),
        });
    }
    Ok(())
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
                let mut end = start;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric()
                        || bytes[end] == b'-'
                        || bytes[end] == b'_')
                {
                    end += 1;
                }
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

/// A switched-on AI app the current staff person can address in the current tenant.
#[derive(Clone, Debug)]
pub struct AddressableApp {
    pub connection_id: i64,
    pub handle: String,
    pub label: String,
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
}

impl AgentAccess {
    /// Live-page subscription for chat updates (new messages, delivery status changes).
    pub fn subscribe_chat(&self) -> bilibi_ui::page::Subscription {
        self.ensure_session_bridge();
        bilibi_ui::page::Subscription {
            receiver: self.chat_changes.subscribe(),
        }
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
        let handle = raw_handle
            .trim()
            .trim_start_matches('@')
            .to_ascii_lowercase();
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
        let row = tx
            .sql()
            .query_opt(
                "SELECT tenant_id,user_id,identity_id,COALESCE(handle,''),agent_id \
                 FROM core_agent_connections \
                 WHERE id=$1 AND revoked_at IS NULL FOR UPDATE",
                &[&id],
            )
            .await?
            .ok_or(OAuthError::NotFound)?;
        let conn_tenant: i64 = row.get(0);
        let conn_user: i64 = row.get(1);
        let conn_identity: Option<i64> = row.get(2);
        let old: String = row.get(3);
        if !owner.owns_connection(conn_tenant, conn_user, conn_identity) {
            return Err(OAuthError::AccessDenied);
        }
        if expected.is_some_and(|exp| !exp.is_empty() && exp != old) {
            return Ok(Some(old));
        }
        let taken = handles_blocking(tx.sql(), conn_tenant, conn_user, conn_identity, Some(id))
            .await?
            .contains(&handle);
        if taken {
            return Err(OAuthError::HandleTaken);
        }
        let new_handle = handle.clone();
        let old_for_audit = old.clone();
        tx.mutate(move |sql| {
            Box::pin(async move {
                sql.execute(
                    "UPDATE core_agent_connections SET handle=$2, updated_at=now() WHERE id=$1",
                    &[&id, &new_handle],
                )
                .await?;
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
        .await?;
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
        tx.commit().await?;
        Ok(None)
    }

    /// Returns the signed-in person's own switched-on AI apps currently working
    /// in `scope.tenant()`, verified through the `Sessions` facade, for `@`
    /// autocomplete in the Chat composer.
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
        let rows = if let Some(identity) = owner.portable_identity() {
            client
                .query(
                    "SELECT c.id, c.handle, COALESCE(c.display_label, c.agent_id), \
                            c.enabled_session_id, c.tenant_id, c.user_id, c.identity_id \
                     FROM core_agent_connections c \
                     WHERE c.revoked_at IS NULL \
                       AND c.handle IS NOT NULL \
                       AND c.enabled_session_id IS NOT NULL \
                       AND COALESCE(c.acting_tenant_id, c.tenant_id) = $1 \
                       AND COALESCE(c.acting_user_id, c.user_id) = $2 \
                       AND ((c.tenant_id = $1 AND c.user_id = $2) OR c.identity_id = $3) \
                     ORDER BY lower(c.handle), c.id",
                    &[&scope.tenant(), &scope.user(), &identity],
                )
                .await?
        } else {
            client
                .query(
                    "SELECT c.id, c.handle, COALESCE(c.display_label, c.agent_id), \
                            c.enabled_session_id, c.tenant_id, c.user_id, c.identity_id \
                     FROM core_agent_connections c \
                     WHERE c.revoked_at IS NULL \
                       AND c.handle IS NOT NULL \
                       AND c.enabled_session_id IS NOT NULL \
                       AND COALESCE(c.acting_tenant_id, c.tenant_id) = $1 \
                       AND COALESCE(c.acting_user_id, c.user_id) = $2 \
                       AND c.tenant_id = $1 AND c.user_id = $2 \
                     ORDER BY lower(c.handle), c.id",
                    &[&scope.tenant(), &scope.user()],
                )
                .await?
        };
        let mut apps = Vec::with_capacity(rows.len());
        for row in rows {
            let id: i64 = row.get(0);
            let handle: String = row.get(1);
            let label: String = row.get(2);
            let session_id: String = row.get(3);
            let conn_tenant: i64 = row.get(4);
            let conn_user: i64 = row.get(5);
            let conn_identity: Option<i64> = row.get(6);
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
            apps.push(AddressableApp {
                connection_id: id,
                handle,
                label,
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
        let pattern = format!(
            "%{}%",
            search.trim().replace('%', "\\%").replace('_', "\\_")
        );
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

    /// Creates a new chat conversation for the signed-in person (browser-only,
    /// refuses impersonation).
    pub async fn create_conversation(
        &self,
        db: &mut Db,
        scope: &Scope,
        title: &str,
    ) -> std::result::Result<String, OAuthError> {
        self_service(scope)?;
        let title = title.trim();
        let len = title.chars().count();
        if len == 0 || len > MAX_TITLE_CHARS {
            return Err(OAuthError::InvalidRequest);
        }
        let id = random_hex_id();
        let tenant = scope.tenant();
        let user = scope.user();
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("agent_chat.conversation.create"),
            )
            .await?;
        bilibi_authz::authorize_key(tx.sql(), scope, crate::contributions::CHAT_VIEW)
            .await
            .map_err(|error| match error {
                Error::Forbidden => OAuthError::AccessDenied,
                other => OAuthError::Other(other),
            })?;
        if reserve_conversation_slot(tx.sql(), tenant, user)
            .await
            .is_err()
        {
            return Err(OAuthError::InvalidRequest);
        }
        let conv_id = id.clone();
        let title_owned = title.to_owned();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let seq: i64 = sql
                    .query_one(
                        "INSERT INTO core_agent_chat_conversations(id, tenant_id, user_id, title) \
                         VALUES($1, $2, $3, $4) RETURNING seq",
                        &[&conv_id, &tenant, &user, &title_owned],
                    )
                    .await?
                    .get(0);
                Ok((
                    (),
                    vec![Change {
                        kind: "agent_chat_conversation".into(),
                        id: seq,
                        old: Value::Null,
                        new: json!({"conversation_id": conv_id}),
                    }],
                ))
            })
        })
        .await?;
        let chat_changes = self.chat_changes.clone();
        tx.after_commit(move || {
            let _ = chat_changes.send(bilibi_ui::page::Change {
                tenant,
                user: Some(user),
            });
        });
        tx.commit().await?;
        Ok(id)
    }

    /// Starts a conversation from its first `@handle` message. The title comes
    /// from that message. Create and the first send share one transaction.
    pub async fn start_conversation(
        &self,
        db: &mut Db,
        scope: &Scope,
        body: &str,
    ) -> std::result::Result<String, ChatError> {
        if self_service(scope).is_err() {
            return Err(ChatError::Forbidden);
        }
        let trimmed = body.trim();
        let char_count = trimmed.chars().count();
        if char_count == 0 {
            return Err(ChatError::Invalid {
                field: "message".into(),
                message: "Write a message before sending.".into(),
            });
        }
        if char_count > MAX_MESSAGE_CHARS {
            return Err(ChatError::Invalid {
                field: "message".into(),
                message: format!("Messages are limited to {MAX_MESSAGE_CHARS} characters."),
            });
        }
        let mentions = extract_mentions(trimmed);
        if mentions.len() != 1 {
            return Err(ChatError::Invalid {
                field: "message".into(),
                message: "Address one AI app with @handle to start a conversation.".into(),
            });
        }
        let handle = mentions[0].clone();
        let addressable =
            self.addressable_chat_apps(db, scope)
                .await
                .map_err(|error| match error {
                    OAuthError::Other(err) => ChatError::Backend(err),
                    _ => ChatError::Forbidden,
                })?;
        let target = addressed_app(&addressable, &handle)?.clone();
        let client = db.get_mut().await.map_err(db_err)?;
        if !tenant_switch::is_enabled(&**client, &self.settings, scope.tenant())
            .await
            .map_err(ChatError::Backend)?
        {
            return Err(ChatError::Refusal(ChatRefusal::new(
                403,
                "ai_tenant_off",
                REASON_TENANT_OFF,
            )));
        }
        let max_queued = self
            .settings
            .get_tenant(&**client, scope.tenant(), CHAT_MAX_QUEUED)
            .await
            .map_err(ChatError::Backend)?
            .as_i64()
            .unwrap_or(50)
            .clamp(1, 1000);
        let mut tx = self
            .mutations
            .begin(
                client,
                scope.mutation_context("agent_chat.conversation.start"),
            )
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
            return Err(ChatError::Refusal(ChatRefusal::new(
                403,
                "ai_tenant_off",
                REASON_TENANT_OFF,
            )));
        }
        let tenant = scope.tenant();
        let user = scope.user();
        reserve_conversation_slot(tx.sql(), tenant, user).await?;
        let conn_row = tx
            .sql()
            .query_opt(
                "SELECT c.enabled_session_id, c.tenant_id, c.user_id, c.identity_id \
                 FROM core_agent_connections c \
                 WHERE c.id=$1 AND c.revoked_at IS NULL \
                   AND COALESCE(c.acting_tenant_id, c.tenant_id)=$2 \
                   AND COALESCE(c.acting_user_id, c.user_id)=$3 \
                 FOR SHARE OF c",
                &[&target.connection_id, &tenant, &user],
            )
            .await
            .map_err(pg_err)?;
        let conn_ok = match conn_row {
            Some(row) => {
                let enabled_session: Option<String> = row.get(0);
                let conn_tenant: i64 = row.get(1);
                let conn_user: i64 = row.get(2);
                let conn_identity: Option<i64> = row.get(3);
                match enabled_session.as_deref() {
                    Some(session_id) => self
                        .holder_live(tx.sql(), conn_tenant, conn_user, conn_identity, session_id)
                        .await
                        .map_err(db_err)?,
                    None => false,
                }
            }
            None => false,
        };
        if !conn_ok {
            return Err(ChatError::Invalid {
                field: "message".into(),
                message: format!("@{handle} is no longer switched on in this tenant."),
            });
        }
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
                    "@{handle} already has {max_queued} waiting messages. Wait for it to collect them before sending more."
                ),
            )));
        }
        let conv_id = random_hex_id();
        let msg_id = random_hex_id();
        let title = conversation_title_from_message(trimmed);
        let body_owned = trimmed.to_owned();
        let conn_id = target.connection_id;
        let conv_for_mut = conv_id.clone();
        let msg_for_mut = msg_id.clone();
        tx.mutate(move |sql| {
            Box::pin(async move {
                let conv_seq: i64 = sql
                    .query_one(
                        "INSERT INTO core_agent_chat_conversations(id, tenant_id, user_id, title) \
                         VALUES($1, $2, $3, $4) RETURNING seq",
                        &[&conv_for_mut, &tenant, &user, &title],
                    )
                    .await?
                    .get(0);
                let msg_seq: i64 = sql
                    .query_one(
                        "INSERT INTO core_agent_chat_messages \
                         (id, conversation_id, tenant_id, user_id, direction, connection_id, body, status) \
                         VALUES ($1, $2, $3, $4, 'staff', $5, $6, 'queued') \
                         RETURNING seq",
                        &[
                            &msg_for_mut,
                            &conv_for_mut,
                            &tenant,
                            &user,
                            &conn_id,
                            &body_owned,
                        ],
                    )
                    .await?
                    .get(0);
                sql.execute(
                    "SELECT pg_notify($1, $2)",
                    &[&CHAT_NOTIFY_CHANNEL, &format!("conn:{conn_id}")],
                )
                .await?;
                Ok((
                    (),
                    vec![
                        Change {
                            kind: "agent_chat_conversation".into(),
                            id: conv_seq,
                            old: Value::Null,
                            new: json!({"conversation_id": conv_for_mut}),
                        },
                        Change {
                            kind: "agent_chat_message".into(),
                            id: msg_seq,
                            old: Value::Null,
                            new: json!({
                                "message_id": msg_for_mut,
                                "conversation_id": conv_for_mut,
                                "direction": "staff",
                                "connection_id": conn_id,
                                "status": "queued",
                                "char_count": char_count,
                            }),
                        },
                    ],
                ))
            })
        })
        .await?;
        let chat_changes = self.chat_changes.clone();
        tx.after_commit(move || {
            let _ = chat_changes.send(bilibi_ui::page::Change {
                tenant,
                user: Some(user),
            });
        });
        tx.commit().await?;
        Ok(conv_id)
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
        let fetch_limit = THREAD_PAGE_SIZE + 1;
        let msg_rows = client
            .query(
                "SELECT m.seq, m.id, m.conversation_id, m.direction, m.connection_id, \
                        COALESCE(c.handle, ''), COALESCE(c.display_label, c.agent_id), \
                        m.in_reply_to_id, m.body, m.status, m.failure_reason, \
                        m.delivery_count, m.created_at \
                 FROM core_agent_chat_messages m \
                 JOIN core_agent_connections c ON c.id = m.connection_id \
                 WHERE m.conversation_id=$1 AND m.tenant_id=$2 AND m.user_id=$3 \
                   AND ($4::bigint IS NULL OR m.seq < $4) \
                 ORDER BY m.seq DESC \
                 LIMIT $5",
                &[
                    &conversation_id,
                    &scope.tenant(),
                    &scope.user(),
                    &before_seq,
                    &fetch_limit,
                ],
            )
            .await?;
        let has_older = msg_rows.len() as i64 > THREAD_PAGE_SIZE;
        let mut messages: Vec<ChatMessage> = msg_rows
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
            })
            .collect();
        messages.reverse();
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
        body: &str,
    ) -> std::result::Result<ChatMessage, ChatError> {
        if self_service(scope).is_err() {
            return Err(ChatError::Forbidden);
        }
        if !valid_chat_id(conversation_id) {
            return Err(ChatError::NotFound);
        }
        let trimmed = body.trim();
        let char_count = trimmed.chars().count();
        if char_count == 0 {
            return Err(ChatError::Invalid {
                field: "message".into(),
                message: "Write a message before sending.".into(),
            });
        }
        if char_count > MAX_MESSAGE_CHARS {
            return Err(ChatError::Invalid {
                field: "message".into(),
                message: format!("Messages are limited to {MAX_MESSAGE_CHARS} characters."),
            });
        }
        let mentions = extract_mentions(trimmed);
        if mentions.len() > 1 {
            return Err(ChatError::Invalid {
                field: "message".into(),
                message: "Address one AI app per message.".into(),
            });
        }
        let addressable =
            self.addressable_chat_apps(db, scope)
                .await
                .map_err(|error| match error {
                    OAuthError::Other(err) => ChatError::Backend(err),
                    _ => ChatError::Forbidden,
                })?;
        let client = db.get_mut().await.map_err(db_err)?;
        if !tenant_switch::is_enabled(&**client, &self.settings, scope.tenant())
            .await
            .map_err(ChatError::Backend)?
        {
            return Err(ChatError::Refusal(ChatRefusal::new(
                403,
                "ai_tenant_off",
                REASON_TENANT_OFF,
            )));
        }
        let max_queued = self
            .settings
            .get_tenant(&**client, scope.tenant(), CHAT_MAX_QUEUED)
            .await
            .map_err(ChatError::Backend)?
            .as_i64()
            .unwrap_or(50)
            .clamp(1, 1000);
        let mut tx = self
            .mutations
            .begin(client, scope.mutation_context("agent_chat.message.send"))
            .await
            .map_err(ChatError::Backend)?;
        bilibi_authz::authorize_key(tx.sql(), scope, crate::contributions::CHAT_VIEW)
            .await
            .map_err(|error| match error {
                Error::Forbidden => ChatError::Forbidden,
                other => ChatError::Backend(other),
            })?;
        // Shared lock before the conversation row. Turning AI Connect off takes
        // the exclusive lock first, then the open messages, so the two cannot
        // pass each other.
        self.settings
            .lock_tenant_override_shared(tx.sql(), scope.tenant(), tenant_switch::TENANT_AI_ENABLED)
            .await
            .map_err(ChatError::Backend)?;
        if !tenant_switch::is_enabled(tx.sql(), &self.settings, scope.tenant())
            .await
            .map_err(ChatError::Backend)?
        {
            return Err(ChatError::Refusal(ChatRefusal::new(
                403,
                "ai_tenant_off",
                REASON_TENANT_OFF,
            )));
        }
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
            addressed_app(&addressable, handle)?.clone()
        } else if let Some(conn_id) = last_replied {
            match addressable.iter().find(|app| app.connection_id == conn_id) {
                Some(app) => app.clone(),
                None => {
                    return Err(ChatError::Invalid {
                        field: "message".into(),
                        message: "The app that last replied is no longer switched on in this tenant. Address an AI app with @handle.".into(),
                    });
                }
            }
        } else {
            return Err(ChatError::Invalid {
                field: "message".into(),
                message: "Address one of your switched-on AI apps with @handle.".into(),
            });
        };
        // Recheck connection is still live, on (via Sessions facade), and working in this tenant under lock.
        let conn_row = tx
            .sql()
            .query_opt(
                "SELECT c.enabled_session_id, c.tenant_id, c.user_id, c.identity_id \
                 FROM core_agent_connections c \
                 WHERE c.id=$1 AND c.revoked_at IS NULL \
                   AND COALESCE(c.acting_tenant_id, c.tenant_id)=$2 \
                   AND COALESCE(c.acting_user_id, c.user_id)=$3 \
                 FOR SHARE OF c",
                &[&target.connection_id, &scope.tenant(), &scope.user()],
            )
            .await
            .map_err(pg_err)?;
        let conn_ok = match conn_row {
            Some(row) => {
                let enabled_session: Option<String> = row.get(0);
                let conn_tenant: i64 = row.get(1);
                let conn_user: i64 = row.get(2);
                let conn_identity: Option<i64> = row.get(3);
                match enabled_session.as_deref() {
                    Some(session_id) => self
                        .holder_live(tx.sql(), conn_tenant, conn_user, conn_identity, session_id)
                        .await
                        .map_err(db_err)?,
                    None => false,
                }
            }
            None => false,
        };
        if !conn_ok {
            return Err(ChatError::Invalid {
                field: "message".into(),
                message: format!(
                    "@{} is no longer switched on in this tenant.",
                    target.handle
                ),
            });
        }
        let queued_count: i64 = tx
            .sql()
            .query_one(
                "SELECT count(*) FROM core_agent_chat_messages \
                 WHERE connection_id=$1 AND tenant_id=$2 AND direction='staff' \
                   AND status IN ('queued','delivered') AND erased_at IS NULL",
                &[&target.connection_id, &scope.tenant()],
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
        let msg_id = random_hex_id();
        let tenant = scope.tenant();
        let user = scope.user();
        let conv_id = conversation_id.to_owned();
        let conn_id = target.connection_id;
        let body_owned = trimmed.to_owned();
        let msg_id_for_mut = msg_id.clone();
        let conv_id_for_mut = conv_id.clone();
        let (seq, created_at) = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql
                        .query_one(
                            "INSERT INTO core_agent_chat_messages \
                             (id, conversation_id, tenant_id, user_id, direction, connection_id, body, status) \
                             VALUES ($1, $2, $3, $4, 'staff', $5, $6, 'queued') \
                             RETURNING seq, created_at",
                            &[&msg_id_for_mut, &conv_id_for_mut, &tenant, &user, &conn_id, &body_owned],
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
                    // Audit carries metadata only; message text stays out of audit.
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
        let chat_changes = self.chat_changes.clone();
        tx.after_commit(move || {
            let _ = chat_changes.send(bilibi_ui::page::Change {
                tenant,
                user: Some(user),
            });
        });
        tx.commit().await?;
        Ok(ChatMessage {
            seq,
            id: msg_id,
            conversation_id: conv_id,
            direction: "staff".into(),
            connection_id: conn_id,
            app_handle: target.handle,
            app_label: target.label,
            in_reply_to_id: None,
            body: trimmed.to_owned(),
            status: "queued".into(),
            failure_reason: None,
            delivery_count: 0,
            created_at,
        })
    }
}
