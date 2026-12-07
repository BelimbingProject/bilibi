//! Thin staff-to-AI chat transport (ADR 40).
//!
//! Staff write messages on `/ai/chat/{id}` addressing one of their own
//! switched-on AI apps with `@handle` (or omitting `@` to follow up with the
//! app that last replied). Apps collect messages by calling `chat_next` (which
//! waits up to 25 s on PostgreSQL `LISTEN/NOTIFY` while holding no pooled
//! database connection) and reply with `chat_reply`. Message text stays out of
//! audit and the exchange log; `chat_privacy.rs` registers messages as a
//! personal-data store with a tenant retention setting (default 90 days).
use crate::{self_service, tenant_switch, AgentAccess, OAuthError};
use bilibi_agent_api::{
    valid_chat_id, ChatError, ChatFuture, ChatNextInput, ChatRefusal, ChatReplyInput, ChatTransport,
};
use bilibi_database::{Change, Db, Error, Notice, Result};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant, SystemTime},
};
use tokio_postgres::{GenericClient, Transaction};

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
/// Default number of messages loaded per page in a conversation thread.
pub const THREAD_PAGE_SIZE: i64 = 50;
/// Maximum replies an AI app may send to one staff message.
pub const MAX_REPLIES_PER_MESSAGE: i64 = 5;
/// Maximum message IDs accepted in one `chat_next` `ack` list.
const MAX_ACK_IDS: usize = 100;

pub(crate) const REASON_TENANT_OFF: &str = "An administrator turned AI Connect off in this tenant.";
pub(crate) const REASON_SWITCHED_OFF: &str = "The AI app was switched off.";
pub(crate) const REASON_REVOKED: &str = "The AI connection was revoked.";
pub(crate) const REASON_SESSION_ENDED: &str = "The browser session ended.";
pub(crate) const REASON_TENANT_MOVED: &str = "The AI app moved to another tenant.";

fn pg_err(error: tokio_postgres::Error) -> ChatError {
    ChatError::Backend(Error::from(error))
}

fn db_err(error: impl Into<Error>) -> ChatError {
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

/// Marks queued messages for `connection_ids` (optionally scoped to
/// `tenant_filter`) as `not_delivered`, sends PostgreSQL notifications so
/// waiting `chat_next` calls end immediately, and returns both affected
/// `(tenant_id, user_id)` pairs and metadata-only `Change` records.
pub(crate) async fn fail_queued_for_connections_in(
    sql: &(impl GenericClient + Sync),
    connection_ids: &[i64],
    tenant_filter: Option<i64>,
    reason: &str,
) -> Result<(Vec<(i64, i64)>, Vec<Change>)> {
    if connection_ids.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let rows = match tenant_filter {
        Some(tenant) => {
            sql.query(
                "UPDATE core_agent_chat_messages \
                 SET status='not_delivered', failure_reason=$3, ended_at=now() \
                 WHERE connection_id=ANY($1) AND tenant_id=$2 AND direction='staff' AND status='queued' \
                 RETURNING seq, id, tenant_id, user_id",
                &[&connection_ids, &tenant, &reason],
            )
            .await?
        }
        None => {
            sql.query(
                "UPDATE core_agent_chat_messages \
                 SET status='not_delivered', failure_reason=$2, ended_at=now() \
                 WHERE connection_id=ANY($1) AND direction='staff' AND status='queued' \
                 RETURNING seq, id, tenant_id, user_id",
                &[&connection_ids, &reason],
            )
            .await?
        }
    };
    for &id in connection_ids {
        let payload = format!("conn:{id}");
        sql.execute(
            "SELECT pg_notify($1, $2)",
            &[&CHAT_NOTIFY_CHANNEL, &payload],
        )
        .await?;
    }
    let mut recipients = Vec::new();
    let mut changes = Vec::with_capacity(rows.len());
    for row in rows {
        let seq: i64 = row.get(0);
        let msg_id: String = row.get(1);
        let pair = (row.get(2), row.get(3));
        if !recipients.contains(&pair) {
            recipients.push(pair);
        }
        changes.push(Change {
            kind: "agent_chat_message".into(),
            id: seq,
            old: json!({"status": "queued"}),
            new: json!({
                "message_id": msg_id,
                "status": "not_delivered",
                "failure_reason": reason,
            }),
        });
    }
    Ok((recipients, changes))
}

/// Marks all queued messages in `tenant_id` as `not_delivered` when tenant AI
/// Connect is turned off, wakes all waiting `chat_next` calls in that tenant,
/// and returns affected `user_id`s and metadata-only `Change` records.
pub(crate) async fn fail_queued_for_tenant_in(
    sql: &(impl GenericClient + Sync),
    tenant_id: i64,
    reason: &str,
) -> Result<(Vec<i64>, Vec<Change>)> {
    let rows = sql
        .query(
            "UPDATE core_agent_chat_messages \
             SET status='not_delivered', failure_reason=$2, ended_at=now() \
             WHERE tenant_id=$1 AND direction='staff' AND status='queued' \
             RETURNING seq, id, user_id",
            &[&tenant_id, &reason],
        )
        .await?;
    let payload = format!("tenant:{tenant_id}");
    sql.execute(
        "SELECT pg_notify($1, $2)",
        &[&CHAT_NOTIFY_CHANNEL, &payload],
    )
    .await?;
    let mut users = Vec::new();
    let mut changes = Vec::with_capacity(rows.len());
    for row in rows {
        let seq: i64 = row.get(0);
        let msg_id: String = row.get(1);
        let user: i64 = row.get(2);
        if !users.contains(&user) {
            users.push(user);
        }
        changes.push(Change {
            kind: "agent_chat_message".into(),
            id: seq,
            old: json!({"status": "queued"}),
            new: json!({
                "message_id": msg_id,
                "status": "not_delivered",
                "failure_reason": reason,
            }),
        });
    }
    Ok((users, changes))
}

impl AgentAccess {
    /// Level-triggered cleanup: checks queued messages for `(scope.tenant(),
    /// scope.user())` against live connection state and the `Sessions` facade,
    /// marking orphaned messages `not_delivered` with `Change` records.
    async fn fail_orphaned_chat_messages(&self, db: &mut Db, scope: &Scope) -> Result<()> {
        let tenant = scope.tenant();
        let user = scope.user();
        struct OrphanCandidate {
            conn_id: i64,
            revoked: bool,
            enabled_session: Option<String>,
            conn_tenant: i64,
            conn_user: i64,
            identity: Option<i64>,
            working_tenant: i64,
        }
        let candidates: Vec<OrphanCandidate> = {
            let client = db.get().await?;
            client
                .query(
                    "SELECT DISTINCT c.id, c.revoked_at IS NOT NULL, c.enabled_session_id, \
                            c.tenant_id, c.user_id, c.identity_id, \
                            COALESCE(c.acting_tenant_id, c.tenant_id) \
                     FROM core_agent_chat_messages m \
                     JOIN core_agent_connections c ON c.id = m.connection_id \
                     WHERE m.tenant_id=$1 AND m.user_id=$2 \
                       AND m.direction='staff' AND m.status='queued'",
                    &[&tenant, &user],
                )
                .await?
                .into_iter()
                .map(|r| OrphanCandidate {
                    conn_id: r.get(0),
                    revoked: r.get(1),
                    enabled_session: r.get(2),
                    conn_tenant: r.get(3),
                    conn_user: r.get(4),
                    identity: r.get(5),
                    working_tenant: r.get(6),
                })
                .collect()
        };
        if candidates.is_empty() {
            return Ok(());
        }
        let mut to_fail: Vec<(i64, &'static str)> = Vec::new();
        {
            let client = db.get().await?;
            for c in candidates {
                if c.revoked {
                    to_fail.push((c.conn_id, REASON_REVOKED));
                } else if c.working_tenant != tenant {
                    to_fail.push((c.conn_id, REASON_TENANT_MOVED));
                } else if let Some(session_id) = c.enabled_session.as_deref() {
                    if !self
                        .holder_live(
                            &**client,
                            c.conn_tenant,
                            c.conn_user,
                            c.identity,
                            session_id,
                        )
                        .await?
                    {
                        to_fail.push((c.conn_id, REASON_SESSION_ENDED));
                    }
                } else {
                    to_fail.push((c.conn_id, REASON_SWITCHED_OFF));
                }
            }
        }
        if to_fail.is_empty() {
            return Ok(());
        }
        let client = db.get_mut().await?;
        let mut tx = self
            .mutations
            .begin(
                client,
                bilibi_database::Context::system(
                    tenant,
                    "core/agent.chat",
                    "agent_chat.message.expire_orphaned",
                ),
            )
            .await?;
        let fail_conn_ids: Vec<i64> = to_fail.iter().map(|(id, _)| *id).collect();
        let has_queued = !tx
            .sql()
            .query(
                "SELECT seq FROM core_agent_chat_messages \
                 WHERE tenant_id=$1 AND connection_id=ANY($2) \
                   AND direction='staff' AND status='queued' \
                 FOR UPDATE",
                &[&tenant, &fail_conn_ids],
            )
            .await?
            .is_empty();
        if !has_queued {
            return Ok(());
        }
        tx.mutate(move |sql| {
            Box::pin(async move {
                let mut all_changes = Vec::new();
                for (conn_id, reason) in to_fail {
                    let (_, changes) =
                        fail_queued_for_connections_in(sql, &[conn_id], Some(tenant), reason)
                            .await?;
                    all_changes.extend(changes);
                }
                Ok(((), all_changes))
            })
        })
        .await?;
        tx.commit().await?;
        Ok(())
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
        // Check uniqueness among live connections of the same owner/identity.
        let taken = if let Some(identity) = conn_identity {
            tx.sql()
                .query_opt(
                    "SELECT 1 FROM core_agent_connections \
                     WHERE id<>$1 AND revoked_at IS NULL AND handle=$2 \
                       AND ((tenant_id=$3 AND user_id=$4) OR identity_id=$5)",
                    &[&id, &handle, &conn_tenant, &conn_user, &identity],
                )
                .await?
                .is_some()
        } else {
            tx.sql()
                .query_opt(
                    "SELECT 1 FROM core_agent_connections \
                     WHERE id<>$1 AND revoked_at IS NULL AND handle=$2 \
                       AND tenant_id=$3 AND user_id=$4",
                    &[&id, &handle, &conn_tenant, &conn_user],
                )
                .await?
                .is_some()
        };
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

    /// Loads one conversation and a bounded page of its messages for the owning
    /// staff person (refusing impersonation, delegation, and setup operators).
    /// Returns `(detail, messages_in_chronological_order, has_older)`.
    pub async fn get_conversation(
        &self,
        db: &mut Db,
        scope: &Scope,
        conversation_id: &str,
        before_seq: Option<i64>,
        limit: i64,
    ) -> std::result::Result<(ConversationDetail, Vec<ChatMessage>, bool), OAuthError> {
        self_service(scope)?;
        if !valid_chat_id(conversation_id) {
            return Err(OAuthError::NotFound);
        }
        let _ = self.fail_orphaned_chat_messages(db, scope).await;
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
        let page_limit = limit.clamp(1, 100);
        let fetch_limit = page_limit + 1;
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
        let has_older = msg_rows.len() as i64 > page_limit;
        let mut messages: Vec<ChatMessage> = msg_rows
            .into_iter()
            .take(page_limit as usize)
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
            match addressable.iter().find(|app| &app.handle == handle) {
                Some(app) => app.clone(),
                None => {
                    return Err(ChatError::Invalid {
                        field: "message".into(),
                        message: format!(
                            "@{handle} is not one of your switched-on AI apps in this tenant."
                        ),
                    });
                }
            }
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

    /// Rechecks that the calling AI connection is live, switched on (with live
    /// holder session via Sessions facade), its owner still holds an active
    /// membership in `scope.tenant()`, it works in `scope.tenant()`, and tenant
    /// AI Connect is turned on.
    async fn check_agent_chat_ready(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> std::result::Result<i64, ChatError> {
        let agent = scope.agent().ok_or(ChatError::Forbidden)?;
        let conn_id = agent.connection();
        if !tenant_switch::is_enabled_for_request(client, &self.settings, scope.tenant()).await? {
            return Err(ChatError::Refusal(ChatRefusal::new(
                403,
                "ai_tenant_off",
                REASON_TENANT_OFF,
            )));
        }
        let row = client
            .query_opt(
                "SELECT revoked_at IS NULL, enabled_session_id, tenant_id, user_id, identity_id, \
                        acting_tenant_id, acting_user_id, acting_company_id \
                 FROM core_agent_connections WHERE id=$1",
                &[&conn_id],
            )
            .await
            .map_err(pg_err)?
            .ok_or(ChatError::Unauthorized)?;
        let live: bool = row.get(0);
        if !live {
            return Err(ChatError::Unauthorized);
        }
        let enabled_session: Option<String> = row.get(1);
        let conn_tenant: i64 = row.get(2);
        let conn_user: i64 = row.get(3);
        let conn_identity: Option<i64> = row.get(4);
        let acting_tenant: Option<i64> = row.get(5);
        let acting_user: Option<i64> = row.get(6);
        let acting_company: Option<i64> = row.get(7);
        let working_tenant = acting_tenant.unwrap_or(conn_tenant);
        let working_user = acting_user.unwrap_or(conn_user);
        let Some(session_id) = enabled_session.as_deref() else {
            return Err(ChatError::Refusal(ChatRefusal::new(
                403,
                "ai_switched_off",
                REASON_SWITCHED_OFF,
            )));
        };
        if !self
            .holder_live(client, conn_tenant, conn_user, conn_identity, session_id)
            .await?
        {
            return Err(ChatError::Refusal(ChatRefusal::new(
                403,
                "ai_switched_off",
                REASON_SESSION_ENDED,
            )));
        }
        if working_tenant != scope.tenant() || working_user != scope.user() {
            return Err(ChatError::Refusal(ChatRefusal::new(
                409,
                "tenant_moved",
                REASON_TENANT_MOVED,
            )));
        }
        let working_target = crate::working::WorkingTarget {
            connection_id: conn_id,
            tenant: conn_tenant,
            user: conn_user,
            enabled_session: Some(session_id),
            acting: acting_tenant.zip(acting_user),
            acting_company,
            identity: conn_identity,
        };
        match self.working_scope_for(client, &working_target).await {
            Ok(_) => Ok(conn_id),
            Err(OAuthError::TenantUnavailable) => Err(ChatError::Refusal(ChatRefusal::new(
                409,
                "tenant_unavailable",
                "Your access to this tenant is no longer available.",
            ))),
            Err(OAuthError::Other(err)) => Err(ChatError::Backend(err)),
            Err(_) => Err(ChatError::Unauthorized),
        }
    }

    async fn try_deliver_batch(
        &self,
        db: &mut Db,
        scope: &Scope,
        conn_id: i64,
        skip_ids: &[String],
        limit: i64,
    ) -> std::result::Result<Vec<Value>, ChatError> {
        let client = db.get_mut().await.map_err(db_err)?;
        let _ = self.check_agent_chat_ready(&**client, scope).await?;
        let mut tx = self
            .mutations
            .begin(client, scope.mutation_context("agent_chat.message.deliver"))
            .await
            .map_err(ChatError::Backend)?;
        let _ = self.check_agent_chat_ready(tx.sql(), scope).await?;
        let tenant = scope.tenant();
        let user = scope.user();
        let rows = tx
            .sql()
            .query(
                "SELECT m.seq, m.id, m.conversation_id, c.title, m.body, m.status, \
                        m.delivery_count, m.created_at \
                 FROM core_agent_chat_messages m \
                 JOIN core_agent_chat_conversations c ON c.id = m.conversation_id \
                 WHERE m.connection_id=$1 AND m.tenant_id=$2 AND m.user_id=$3 \
                   AND m.direction='staff' AND m.status IN ('queued','delivered') \
                   AND m.erased_at IS NULL \
                   AND NOT (m.id = ANY($4)) \
                 ORDER BY m.seq ASC \
                 LIMIT $5 \
                 FOR UPDATE OF m SKIP LOCKED",
                &[&conn_id, &tenant, &user, &skip_ids, &limit],
            )
            .await
            .map_err(pg_err)?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let mut items = Vec::with_capacity(rows.len());
        let mut updates = Vec::with_capacity(rows.len());
        for row in rows {
            let seq: i64 = row.get(0);
            let id: String = row.get(1);
            let conversation_id: String = row.get(2);
            let title: String = row.get(3);
            let body: String = row.get(4);
            let old_status: String = row.get(5);
            let old_count: i32 = row.get(6);
            let created_at: SystemTime = row.get(7);
            let new_count = old_count.saturating_add(1);
            updates.push((seq, id.clone(), old_status, new_count));
            items.push(json!({
                "message_id": id,
                "conversation_id": conversation_id,
                "conversation_title": title,
                "text": body,
                "created_at": crate::confirmations::utc_rfc3339(created_at),
                "delivery_count": new_count,
                "redelivered": new_count > 1,
            }));
        }
        tx.mutate(move |sql| {
            Box::pin(async move {
                let mut changes = Vec::with_capacity(updates.len());
                for (seq, id, old_status, new_count) in updates {
                    sql.execute(
                        "UPDATE core_agent_chat_messages \
                         SET status='delivered', delivery_count=$2, delivered_at=COALESCE(delivered_at, now()) \
                         WHERE seq=$1 AND tenant_id=$3",
                        &[&seq, &new_count, &tenant],
                    )
                    .await?;
                    changes.push(Change {
                        kind: "agent_chat_message".into(),
                        id: seq,
                        old: json!({"status": old_status}),
                        new: json!({
                            "message_id": id,
                            "status": "delivered",
                            "delivery_count": new_count,
                        }),
                    });
                }
                Ok(((), changes))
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
        Ok(items)
    }

    async fn ack_messages(
        &self,
        db: &mut Db,
        scope: &Scope,
        conn_id: i64,
        ack_ids: &[String],
    ) -> std::result::Result<Vec<String>, ChatError> {
        if ack_ids.is_empty() {
            return Ok(Vec::new());
        }
        if ack_ids.len() > MAX_ACK_IDS {
            return Err(ChatError::Invalid {
                field: "ack".into(),
                message: format!("At most {MAX_ACK_IDS} message IDs may be acknowledged at once."),
            });
        }
        let mut unique = Vec::new();
        let mut seen = BTreeSet::new();
        for id in ack_ids {
            if !valid_chat_id(id) {
                return Err(ChatError::Invalid {
                    field: "ack".into(),
                    message: "Each message_id in ack must be a 32-character hex ID.".into(),
                });
            }
            if seen.insert(id.clone()) {
                unique.push(id.clone());
            }
        }
        let client = db.get_mut().await.map_err(db_err)?;
        let mut tx = self
            .mutations
            .begin(client, scope.mutation_context("agent_chat.message.ack"))
            .await
            .map_err(ChatError::Backend)?;
        let _ = self.check_agent_chat_ready(tx.sql(), scope).await?;
        let tenant = scope.tenant();
        let user = scope.user();
        let mut to_mark = Vec::new();
        for id in &unique {
            let row = tx
                .sql()
                .query_opt(
                    "SELECT seq, tenant_id, connection_id, status FROM core_agent_chat_messages \
                     WHERE id=$1 AND connection_id=$2 AND direction='staff' FOR UPDATE",
                    &[id, &conn_id],
                )
                .await
                .map_err(pg_err)?;
            let row = match row {
                Some(row) => row,
                None => {
                    let exists = tx
                        .sql()
                        .query_opt(
                            "SELECT 1 FROM core_agent_chat_messages WHERE id=$1 AND tenant_id=$2 AND direction='staff'",
                            &[id, &tenant],
                        )
                        .await
                        .map_err(pg_err)?
                        .is_some();
                    return Err(if exists {
                        ChatError::Forbidden
                    } else {
                        ChatError::NotFound
                    });
                }
            };
            let seq: i64 = row.get(0);
            let msg_tenant: i64 = row.get(1);
            let msg_conn: i64 = row.get(2);
            let status: String = row.get(3);
            if msg_conn != conn_id {
                return Err(ChatError::Forbidden);
            }
            if msg_tenant != tenant {
                return Err(ChatError::Refusal(ChatRefusal::new(
                    409,
                    "tenant_moved",
                    "This connection now works in a different tenant than that chat message.",
                )));
            }
            if status == "queued" || status == "not_delivered" {
                return Err(ChatError::Refusal(ChatRefusal::new(
                    409,
                    "undelivered_message",
                    "You can only acknowledge a message after it has been delivered.",
                )));
            }
            if status == "delivered" {
                to_mark.push((seq, id.clone()));
            }
        }
        if !to_mark.is_empty() {
            tx.mutate(move |sql| {
                Box::pin(async move {
                    let mut changes = Vec::with_capacity(to_mark.len());
                    for (seq, id) in to_mark {
                        sql.execute(
                            "UPDATE core_agent_chat_messages \
                             SET status='read', acked_at=COALESCE(acked_at, now()) \
                             WHERE seq=$1 AND tenant_id=$2 AND status='delivered'",
                            &[&seq, &tenant],
                        )
                        .await?;
                        changes.push(Change {
                            kind: "agent_chat_message".into(),
                            id: seq,
                            old: json!({"status": "delivered"}),
                            new: json!({"message_id": id, "status": "read"}),
                        });
                    }
                    Ok(((), changes))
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
        }
        Ok(unique)
    }
}

impl ChatTransport for AgentAccess {
    fn next<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: ChatNextInput,
    ) -> ChatFuture<'a, Value> {
        Box::pin(async move {
            if input.wait_seconds > 25 {
                return Err(ChatError::Invalid {
                    field: "wait_seconds".into(),
                    message: "wait_seconds must be between 0 and 25.".into(),
                });
            }
            let limit = match input.limit {
                None => 10_i64,
                Some(n) if (1..=20).contains(&n) => i64::from(n),
                Some(_) => {
                    return Err(ChatError::Invalid {
                        field: "limit".into(),
                        message: "limit must be between 1 and 20.".into(),
                    });
                }
            };
            let conn_id = {
                let client = db.get().await.map_err(db_err)?;
                self.check_agent_chat_ready(&**client, scope).await?
            };
            let acked = self.ack_messages(db, scope, conn_id, &input.ack).await?;
            let first = self
                .try_deliver_batch(db, scope, conn_id, &acked, limit)
                .await?;
            if !first.is_empty() || input.wait_seconds == 0 {
                return Ok(json!({
                    "messages": first,
                    "acked": acked,
                    "timed_out": false,
                }));
            }
            // Ensure the session-end listener is running so ending a browser
            // session immediately wakes waiting chat_next calls.
            self.ensure_session_bridge();
            // Subscribe to PostgreSQL LISTEN/NOTIFY BEFORE re-checking DB so no
            // commit between the check and the wait is missed, then release the
            // pooled DB connection while waiting (ADR 38).
            let Some(notifications) = self.notifications.as_ref() else {
                return Ok(json!({
                    "messages": [],
                    "acked": acked,
                    "timed_out": true,
                }));
            };
            let mut sub = notifications
                .subscribe(CHAT_NOTIFY_CHANNEL)
                .await
                .map_err(ChatError::Backend)?;
            let second = self
                .try_deliver_batch(db, scope, conn_id, &acked, limit)
                .await?;
            if !second.is_empty() {
                return Ok(json!({
                    "messages": second,
                    "acked": acked,
                    "timed_out": false,
                }));
            }
            db.release();
            let conn_tag = format!("conn:{conn_id}");
            let tenant_tag = format!("tenant:{}", scope.tenant());
            let deadline = Instant::now() + Duration::from_secs(input.wait_seconds.min(25));
            loop {
                let now = Instant::now();
                if now >= deadline {
                    return Ok(json!({
                        "messages": [],
                        "acked": acked,
                        "timed_out": true,
                    }));
                }
                let remaining = deadline.saturating_duration_since(now);
                match tokio::time::timeout(remaining, sub.next()).await {
                    Err(_) => {
                        return Ok(json!({
                            "messages": [],
                            "acked": acked,
                            "timed_out": true,
                        }));
                    }
                    Ok(None) => {
                        return Ok(json!({
                            "messages": [],
                            "acked": acked,
                            "timed_out": true,
                        }));
                    }
                    Ok(Some(Notice::Payload(payload)))
                        if payload != conn_tag && payload != tenant_tag =>
                    {
                        continue;
                    }
                    Ok(Some(Notice::Payload(_) | Notice::Refresh)) => {
                        let delivered = self
                            .try_deliver_batch(db, scope, conn_id, &acked, limit)
                            .await?;
                        if !delivered.is_empty() {
                            return Ok(json!({
                                "messages": delivered,
                                "acked": acked,
                                "timed_out": false,
                            }));
                        }
                        db.release();
                    }
                }
            }
        })
    }

    fn reply<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        input: ChatReplyInput,
    ) -> ChatFuture<'a, Value> {
        Box::pin(async move {
            if !valid_chat_id(&input.message_id) {
                return Err(ChatError::Invalid {
                    field: "message_id".into(),
                    message: "Must be a 32-character hex message_id.".into(),
                });
            }
            if let Some(conv) = &input.conversation_id {
                if !valid_chat_id(conv) {
                    return Err(ChatError::Invalid {
                        field: "conversation_id".into(),
                        message: "Must be a 32-character hex conversation_id.".into(),
                    });
                }
            }
            let trimmed = input.text.trim();
            let char_count = trimmed.chars().count();
            if char_count == 0 {
                return Err(ChatError::Invalid {
                    field: "text".into(),
                    message: "Reply text cannot be empty.".into(),
                });
            }
            if char_count > MAX_MESSAGE_CHARS {
                return Err(ChatError::Invalid {
                    field: "text".into(),
                    message: format!("Replies are limited to {MAX_MESSAGE_CHARS} characters."),
                });
            }
            let (conn_id, reply_limit) = {
                let client = db.get().await.map_err(db_err)?;
                let conn_id = self.check_agent_chat_ready(&**client, scope).await?;
                let limit = self
                    .settings
                    .get_tenant(&**client, scope.tenant(), CHAT_REPLIES_PER_MINUTE)
                    .await
                    .map_err(db_err)?
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(30)
                    .clamp(1, 1000);
                (conn_id, limit)
            };
            if !self
                .chat_reply_throttle
                .allow(&format!("conn:{conn_id}"), reply_limit)
            {
                return Err(ChatError::Refusal(ChatRefusal::new(
                    429,
                    "rate_limited",
                    "Reply rate limit exceeded for this connection. Wait a moment and try again.",
                )));
            }
            let client = db.get_mut().await.map_err(db_err)?;
            let mut tx = self
                .mutations
                .begin(client, scope.mutation_context("agent_chat.message.reply"))
                .await
                .map_err(ChatError::Backend)?;
            let _ = self.check_agent_chat_ready(tx.sql(), scope).await?;
            let row = tx
                .sql()
                .query_opt(
                    "SELECT seq, conversation_id, tenant_id, user_id, direction, connection_id, status \
                     FROM core_agent_chat_messages WHERE id=$1 AND connection_id=$2 FOR UPDATE",
                    &[&input.message_id, &conn_id],
                )
                .await
                .map_err(pg_err)?;
            let row = match row {
                Some(row) => row,
                None => {
                    let exists = tx
                        .sql()
                        .query_opt(
                            "SELECT 1 FROM core_agent_chat_messages WHERE id=$1 AND tenant_id=$2",
                            &[&input.message_id, &scope.tenant()],
                        )
                        .await
                        .map_err(pg_err)?
                        .is_some();
                    return Err(if exists {
                        ChatError::Forbidden
                    } else {
                        ChatError::NotFound
                    });
                }
            };
            let parent_seq: i64 = row.get(0);
            let conv_id: String = row.get(1);
            let msg_tenant: i64 = row.get(2);
            let msg_user: i64 = row.get(3);
            let direction: String = row.get(4);
            let msg_conn: i64 = row.get(5);
            let status: String = row.get(6);
            if msg_conn != conn_id {
                return Err(ChatError::Forbidden);
            }
            if msg_tenant != scope.tenant() {
                return Err(ChatError::Refusal(ChatRefusal::new(
                    409,
                    "tenant_moved",
                    "This connection now works in a different tenant than that chat message.",
                )));
            }
            if input
                .conversation_id
                .as_deref()
                .is_some_and(|cid| cid != conv_id)
            {
                return Err(ChatError::Refusal(ChatRefusal::new(
                    400,
                    "wrong_conversation",
                    "That message belongs to a different conversation.",
                )));
            }
            if direction != "staff" || matches!(status.as_str(), "queued" | "not_delivered") {
                return Err(ChatError::Refusal(ChatRefusal::new(
                    409,
                    "undelivered_message",
                    "You can only reply to a message that has been delivered to this connection.",
                )));
            }
            let reply_count: i64 = tx
                .sql()
                .query_one(
                    "SELECT count(*) FROM core_agent_chat_messages \
                     WHERE tenant_id=$1 AND in_reply_to_id=$2 \
                       AND conversation_id=$3 AND seq>$4 AND direction='app'",
                    &[&msg_tenant, &input.message_id, &conv_id, &parent_seq],
                )
                .await
                .map_err(pg_err)?
                .get(0);
            if reply_count >= MAX_REPLIES_PER_MESSAGE {
                return Err(ChatError::Refusal(ChatRefusal::new(
                    409,
                    "reply_limit",
                    "This message already has the maximum number of replies.",
                )));
            }
            let reply_id = random_hex_id();
            let reply_id_mut = reply_id.clone();
            let conv_id_mut = conv_id.clone();
            let parent_id_mut = input.message_id.clone();
            let body_owned = trimmed.to_owned();
            tx.mutate(move |sql| {
                Box::pin(async move {
                    let inserted = sql
                        .query_one(
                            "INSERT INTO core_agent_chat_messages \
                             (id, conversation_id, tenant_id, user_id, direction, connection_id, in_reply_to_id, body, status) \
                             VALUES ($1, $2, $3, $4, 'app', $5, $6, $7, 'sent') \
                             RETURNING seq",
                            &[
                                &reply_id_mut,
                                &conv_id_mut,
                                &msg_tenant,
                                &msg_user,
                                &conn_id,
                                &parent_id_mut,
                                &body_owned,
                            ],
                        )
                        .await?;
                    let reply_seq: i64 = inserted.get(0);
                    sql.execute(
                        "UPDATE core_agent_chat_messages \
                         SET status='replied', \
                             acked_at=COALESCE(acked_at, now()), \
                             replied_at=COALESCE(replied_at, now()) \
                         WHERE seq=$1 AND tenant_id=$2",
                        &[&parent_seq, &msg_tenant],
                    )
                    .await?;
                    sql.execute(
                        "UPDATE core_agent_chat_conversations \
                         SET last_replied_connection_id=$2, updated_at=now() \
                         WHERE id=$1 AND tenant_id=$3",
                        &[&conv_id_mut, &conn_id, &msg_tenant],
                    )
                    .await?;
                    // Audit carries metadata only; reply text stays out of audit.
                    Ok((
                        (),
                        vec![Change {
                            kind: "agent_chat_message".into(),
                            id: reply_seq,
                            old: Value::Null,
                            new: json!({
                                "message_id": reply_id_mut,
                                "conversation_id": conv_id_mut,
                                "in_reply_to_id": parent_id_mut,
                                "direction": "app",
                                "connection_id": conn_id,
                                "status": "sent",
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
                    tenant: msg_tenant,
                    user: Some(msg_user),
                });
            });
            tx.commit().await?;
            Ok(json!({
                "reply_id": reply_id,
                "conversation_id": conv_id,
                "in_reply_to_id": input.message_id,
                "status": "replied",
            }))
        })
    }

    fn verify_message_tenant<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        message_id: &'a str,
    ) -> ChatFuture<'a, ()> {
        Box::pin(async move {
            if !valid_chat_id(message_id) {
                return Err(ChatError::Invalid {
                    field: "chat_message_id".into(),
                    message: "Must be a 32-character hex message_id.".into(),
                });
            }
            let agent = scope.agent().ok_or(ChatError::Forbidden)?;
            let client = db.get().await.map_err(db_err)?;
            let row = client
                .query_opt(
                    "SELECT tenant_id FROM core_agent_chat_messages WHERE id=$1 AND connection_id=$2",
                    &[&message_id, &agent.connection()],
                )
                .await
                .map_err(pg_err)?;
            let row = match row {
                Some(row) => row,
                None => {
                    let exists = client
                        .query_opt(
                            "SELECT 1 FROM core_agent_chat_messages WHERE id=$1 AND tenant_id=$2",
                            &[&message_id, &scope.tenant()],
                        )
                        .await
                        .map_err(pg_err)?
                        .is_some();
                    return Err(if exists {
                        ChatError::Forbidden
                    } else {
                        ChatError::NotFound
                    });
                }
            };
            let msg_tenant: i64 = row.get(0);
            if msg_tenant != scope.tenant() {
                return Err(ChatError::Refusal(ChatRefusal::new(
                    409,
                    "tenant_moved",
                    "This connection now works in a different tenant than that chat message.",
                )));
            }
            Ok(())
        })
    }
}
