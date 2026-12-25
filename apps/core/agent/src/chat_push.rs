//! Durable signed webhook push delivery for AI Chat (ADR 40).
//!
//! When a connection has a `chat_push_url` and sealed `chat_push_secret`,
//! sending a staff message enqueues a `core/agent-chat-push` job carrying only
//! `{ "message_seq": i64 }`. The worker re-verifies tenant AI status,
//! connection liveness and working tenant, resolves and pins the destination
//! through `ConnectorPolicy`, stamps `push_dispatched_at` before releasing the
//! DB connection (so a synchronous `chat_reply` during the webhook request
//! succeeds without `409 undelivered_message`), and POSTs raw signed JSON bytes
//! with `retain_payload: false` so message text never enters the exchange log.
use crate::chat::{
    REASON_REVOKED, REASON_SWITCHED_OFF, REASON_TENANT_MOVED, REASON_TENANT_OFF,
    REASON_TENANT_UNAVAILABLE,
};
use crate::contributions::{CHAT_PUSH_PRINCIPAL, CHAT_PUSH_SETTLE, CHAT_VIEW};
use crate::{change, own_connection_access, tenant_switch, AgentAccess, OAuthError};
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_integration::{Call, ConnectorPolicy, Failure, Origin, Outgoing};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_queue::{
    Ended, Ending, EndingBinding, EndingFuture, Execution, Handler as QueueHandler, HandlerBinding,
    HandlerFuture as QueueFuture, Outcome, State, Worker, ENDINGS, HANDLERS, WORKERS,
};
use bilibi_tenancy::{ReadClient, Scope};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const PUSH_WORKER: &str = "core/agent-chat-push";
pub(crate) const PUSH_SERVICE: &str = "core/agent.chat_push";
pub(crate) const PUSH_ENDED_SERVICE: &str = "core/agent.chat_push_ended";
pub(crate) const CHAT_PUSH_SECRET_OWNER: &str = "core/agent.chat-push-secret";

const PUSH_TIMEOUT: Duration = Duration::from_secs(10);
const PUSH_MAX_RESPONSE_BYTES: u64 = 4_096;
const MAX_URL_LEN: usize = 2_048;

type HmacSha256 = Hmac<Sha256>;

macro_rules! provenance {
    () => {
        Provenance {
            module: "core/agent",
            source: file!(),
            line: line!(),
        }
    };
}

fn push_arguments(args: Value) -> Result<Value> {
    let object = args.as_object().ok_or(Error::Invalid)?;
    if object.len() != 1
        || object
            .get("message_seq")
            .and_then(Value::as_i64)
            .is_none_or(|seq| seq <= 0)
    {
        return Err(Error::Invalid);
    }
    Ok(args)
}

inventory::submit! {
    Contribution::new(
        WORKERS,
        PUSH_WORKER,
        provenance!(),
        &Worker { max_attempts: 5, validate: push_arguments },
    )
}
inventory::submit! {
    Contribution::new(
        HANDLERS,
        PUSH_WORKER,
        provenance!(),
        &HandlerBinding { service: PUSH_SERVICE, capability: CHAT_VIEW },
    )
}
inventory::submit! {
    Contribution::new(
        ENDINGS,
        PUSH_WORKER,
        provenance!(),
        &EndingBinding {
            service: PUSH_ENDED_SERVICE,
            principal: CHAT_PUSH_PRINCIPAL,
            capability: CHAT_PUSH_SETTLE,
        },
    )
}

/// Computes `v1=<hex HMAC-SHA256>` over `"{timestamp}.{delivery_id}." + body`.
pub(crate) fn sign_push_payload(
    secret: &[u8],
    timestamp: u64,
    delivery_id: &str,
    body: &[u8],
) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC-SHA256 accepts any key length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(delivery_id.as_bytes());
    mac.update(b".");
    mac.update(body);
    let tag = mac.finalize().into_bytes();
    format!("v1={}", data_encoding::HEXLOWER.encode(&tag))
}

/// Sanitized origin + path display of a stored push URL (never query, userinfo,
/// fragment, or secret).
pub(crate) fn sanitize_push_url_display(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(mut url) if url.has_host() => {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            url.to_string()
        }
        _ => raw.split(['?', '#']).next().unwrap_or_default().to_owned(),
    }
}

/// Validates a push webhook URL against scheme, syntax, length, and
/// `ConnectorPolicy` (plain `http://` is admitted only when explicitly listed
/// in `integration.connector_allowed_destinations`).
pub(crate) async fn validate_push_url(
    settings: &bilibi_settings::Settings,
    client: &dyn ReadClient,
    raw: &str,
) -> std::result::Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.len() < 8 || trimmed.len() > MAX_URL_LEN {
        return Err("Push address must be between 8 and 2,048 characters.");
    }
    if trimmed.chars().any(char::is_control) {
        return Err("Push address must not contain control characters.");
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| "Enter a valid HTTPS push address.")?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Push address must not include a username or password.");
    }
    if parsed.fragment().is_some() {
        return Err("Push address must not include a #fragment.");
    }
    let Some(host) = parsed.host_str().filter(|h| !h.is_empty()) else {
        return Err("Push address must include a host.");
    };
    let Some(port) = parsed.port_or_known_default() else {
        return Err("Push address must use a valid port.");
    };
    match parsed.scheme() {
        "https" => Ok(trimmed.to_owned()),
        "http" => {
            let policy = ConnectorPolicy::load(settings, client)
                .await
                .map_err(|_| "Could not load connector destination policy.")?;
            if policy.allows_explicitly(host, port) {
                Ok(trimmed.to_owned())
            } else {
                Err("Push address must use https:// (plain http:// is allowed only for hosts listed in connector allowed destinations).")
            }
        }
        _ => Err("Push address must use https://."),
    }
}

/// Validates an optional app deep-link URL (`https://`, `claude://`, or
/// `claude-cli://` only — never `javascript:` or `data:`).
pub(crate) fn validate_app_url(raw: &str) -> std::result::Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.len() < 8 || trimmed.len() > MAX_URL_LEN {
        return Err("App link must be between 8 and 2,048 characters.");
    }
    if trimmed.chars().any(char::is_control) {
        return Err("App link must not contain control characters.");
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| "Enter a valid https://, claude://, or claude-cli:// app link.")?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("App link must not include a username or password.");
    }
    match parsed.scheme() {
        "https" => {
            if parsed.host_str().is_none_or(str::is_empty) {
                return Err("HTTPS app link must include a host.");
            }
            Ok(trimmed.to_owned())
        }
        "claude" | "claude-cli" => Ok(trimmed.to_owned()),
        _ => Err("App link must start with https://, claude://, or claude-cli://."),
    }
}

/// Result of updating push delivery settings on an AI connection.
pub(crate) struct SetChatPushResult {
    pub id: i64,
    pub agent_id: String,
    pub label: String,
    pub chat_push_configured: bool,
    pub chat_push_url: Option<String>,
    pub chat_app_url: Option<String>,
    pub signing_secret: Option<String>,
}

/// Input to [`AgentAccess::set_chat_push_in_tx`].
pub(crate) struct SetChatPushInput {
    pub id: i64,
    pub push_url: Option<String>,
    /// `None` leaves the existing `chat_app_url` unchanged; `Some(None)` clears it.
    pub app_url: Option<Option<String>>,
    pub rotate_secret: bool,
}

impl AgentAccess {
    pub(crate) async fn set_chat_push_in_tx(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: SetChatPushInput,
    ) -> std::result::Result<SetChatPushResult, OAuthError> {
        own_connection_access(scope)?;
        if input.push_url.is_some() && !self.settings.encryption_available() {
            return Err(OAuthError::InvalidRequest);
        }
        let owner = self.viewer_connections_owner(tx.sql(), scope).await?;
        let (owner_t, owner_u, owner_id) =
            (owner.tenant(), owner.user(), owner.portable_identity());
        let row = tx
            .sql()
            .query_opt(
                "SELECT id, tenant_id, user_id, identity_id, agent_id, \
                        COALESCE(display_label, agent_id), chat_push_url, \
                        chat_push_secret IS NOT NULL, chat_app_url \
                 FROM core_agent_connections \
                 WHERE id=$1 AND revoked_at IS NULL \
                   AND (($4::bigint IS NOT NULL AND identity_id=$4) \
                        OR (identity_id IS NULL AND tenant_id=$2 AND user_id=$3)) \
                 FOR UPDATE",
                &[&input.id, &owner_t, &owner_u, &owner_id],
            )
            .await?
            .ok_or(OAuthError::NotFound)?;
        let conn_id: i64 = row.get(0);
        let conn_tenant: i64 = row.get(1);
        let conn_user: i64 = row.get(2);
        let conn_identity: Option<i64> = row.get(3);
        let agent_id: String = row.get(4);
        let label: String = row.get(5);
        let old_push_url: Option<String> = row.get(6);
        let had_secret: bool = row.get(7);
        let old_app_url: Option<String> = row.get(8);

        let next_app_url = match input.app_url {
            Some(v) => v,
            None => old_app_url.clone(),
        };
        let (new_secret_plain, new_secret_sealed, rotated) = match input.push_url.as_deref() {
            Some(_) if !had_secret || input.rotate_secret => {
                let raw = crate::secrets::secret()?;
                let sealed = self.settings.seal_owned(
                    CHAT_PUSH_SECRET_OWNER,
                    conn_tenant,
                    conn_id,
                    &json!(raw),
                )?;
                let bytes = serde_json::to_vec(&sealed).map_err(|_| Error::Internal)?;
                (Some(raw), Some(Some(bytes)), true)
            }
            Some(_) => (None, None, false),
            None => (None, Some(None), false),
        };
        let old_push_display = old_push_url.as_deref().map(sanitize_push_url_display);
        let new_push_url = match (input.push_url, &old_push_url, &old_push_display) {
            (Some(submitted), Some(existing), Some(existing_display))
                if submitted == *existing_display =>
            {
                Some(existing.clone())
            }
            (other, _, _) => other,
        };
        let new_push_display = new_push_url.as_deref().map(sanitize_push_url_display);
        let new_app_for_mut = next_app_url.clone();
        let old_app_for_audit = old_app_url.clone();
        let new_push_display_audit = new_push_display.clone();
        let new_app_audit = next_app_url.clone();
        let clearing = new_push_url.is_none();

        tx.mutate(move |sql| {
            Box::pin(async move {
                match new_secret_sealed {
                    Some(Some(bytes)) => {
                        sql.execute(
                            "UPDATE core_agent_connections \
                             SET chat_push_url=$2, chat_push_secret=$3, chat_app_url=$4, updated_at=now() \
                             WHERE id=$1",
                            &[&conn_id, &new_push_url, &bytes, &new_app_for_mut],
                        )
                        .await?;
                    }
                    Some(None) => {
                        sql.execute(
                            "UPDATE core_agent_connections \
                             SET chat_push_url=NULL, chat_push_secret=NULL, \
                                 chat_push_last_status=NULL, chat_push_last_error=NULL, chat_push_last_at=NULL, \
                                 chat_app_url=$2, updated_at=now() \
                             WHERE id=$1",
                            &[&conn_id, &new_app_for_mut],
                        )
                        .await?;
                    }
                    None => {
                        sql.execute(
                            "UPDATE core_agent_connections \
                             SET chat_push_url=$2, chat_app_url=$3, updated_at=now() \
                             WHERE id=$1",
                            &[&conn_id, &new_push_url, &new_app_for_mut],
                        )
                        .await?;
                    }
                }
                Ok((
                    (),
                    vec![change(
                        "agent_connection",
                        conn_id,
                        json!({
                            "chat_push_configured": old_push_url.is_some() && had_secret,
                            "chat_push_url": old_push_display,
                            "chat_app_url": old_app_for_audit,
                        }),
                        json!({
                            "chat_push_configured": !clearing,
                            "chat_push_url": new_push_display_audit,
                            "chat_app_url": new_app_audit,
                            "secret_rotated": rotated,
                        }),
                    )],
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
        Ok(SetChatPushResult {
            id: conn_id,
            agent_id,
            label,
            chat_push_configured: !clearing,
            chat_push_url: new_push_display,
            chat_app_url: next_app_url,
            signing_secret: new_secret_plain,
        })
    }
}

struct PushTarget {
    seq: i64,
    message_id: String,
    conversation_id: String,
    tenant_id: i64,
    tenant_name: String,
    user_id: i64,
    conn_id: i64,
    handle: String,
    body: String,
    created_at: SystemTime,
    scheduled: bool,
    page_context: Option<Value>,
    push_url: String,
    host: String,
    port: u16,
    secret: String,
    policy: ConnectorPolicy,
}

enum LoadDecision {
    Send(Box<PushTarget>),
    Done,
    Fail {
        conn_id: i64,
        user_id: i64,
        message_id: String,
        reason: String,
        last_error: Option<String>,
        cancel_code: Option<&'static str>,
    },
}

pub(crate) struct ChatPushHandler {
    pub access: Arc<AgentAccess>,
}

impl ChatPushHandler {
    async fn load_target(&self, db: &Db, tenant: i64, seq: i64) -> Result<LoadDecision> {
        let client = db.get().await?;
        let Some(row) = client
            .query_opt(
                "SELECT m.id, m.conversation_id, m.tenant_id, m.user_id, m.direction, \
                        m.status, m.erased_at IS NOT NULL, m.body, m.created_at, m.page_context, \
                        c.id, c.tenant_id, c.user_id, c.identity_id, c.revoked_at IS NOT NULL, \
                        c.enabled_session_id, c.acting_tenant_id, c.acting_user_id, \
                        c.acting_company_id, COALESCE(c.handle, ''), \
                        c.chat_push_url, c.chat_push_secret, t.name, m.scheduled \
                 FROM core_agent_chat_messages m \
                 JOIN core_agent_connections c ON c.id = m.connection_id \
                 JOIN tenants t ON t.id = m.tenant_id \
                 WHERE m.seq=$1 AND m.tenant_id=$2",
                &[&seq, &tenant],
            )
            .await?
        else {
            return Ok(LoadDecision::Done);
        };
        let message_id: String = row.get(0);
        let conversation_id: String = row.get(1);
        let msg_tenant: i64 = row.get(2);
        let msg_user: i64 = row.get(3);
        let direction: String = row.get(4);
        let status: String = row.get(5);
        let erased: bool = row.get(6);
        if direction != "staff" || erased || status != "queued" {
            return Ok(LoadDecision::Done);
        }
        let scheduled = row.get::<_, bool>(23);
        let body: String = row.get(7);
        let created_at: SystemTime = row.get(8);
        let stored_context: Option<Value> = row.get(9);
        let conn_id: i64 = row.get(10);
        let conn_tenant: i64 = row.get(11);
        let conn_user: i64 = row.get(12);
        let conn_identity: Option<i64> = row.get(13);
        let revoked: bool = row.get(14);
        let enabled_session: Option<String> = row.get(15);
        let acting_tenant: Option<i64> = row.get(16);
        let acting_user: Option<i64> = row.get(17);
        let acting_company: Option<i64> = row.get(18);
        let handle: String = row.get(19);
        let push_url: Option<String> = row.get(20);
        let push_secret_bytes: Option<Vec<u8>> = row.get(21);
        let tenant_name: String = row.get(22);

        let (Some(push_url), Some(secret_bytes)) = (push_url, push_secret_bytes) else {
            // Push was cleared after enqueue; leave queued for chat_next fallback.
            return Ok(LoadDecision::Done);
        };

        if !tenant_switch::is_enabled_for_request(&**client, &self.access.settings, msg_tenant)
            .await?
        {
            return Ok(LoadDecision::Fail {
                conn_id,
                user_id: msg_user,
                message_id,
                reason: REASON_TENANT_OFF.into(),
                last_error: None,
                cancel_code: None,
            });
        }
        if revoked {
            return Ok(LoadDecision::Fail {
                conn_id,
                user_id: msg_user,
                message_id,
                reason: REASON_REVOKED.into(),
                last_error: None,
                cancel_code: None,
            });
        }
        let Some(session_id) = enabled_session.as_deref() else {
            return Ok(LoadDecision::Fail {
                conn_id,
                user_id: msg_user,
                message_id,
                reason: REASON_SWITCHED_OFF.into(),
                last_error: None,
                cancel_code: None,
            });
        };
        let working_tenant = acting_tenant.unwrap_or(conn_tenant);
        let working_user = acting_user.unwrap_or(conn_user);
        if working_tenant != msg_tenant || working_user != msg_user {
            return Ok(LoadDecision::Fail {
                conn_id,
                user_id: msg_user,
                message_id,
                reason: REASON_TENANT_MOVED.into(),
                last_error: None,
                cancel_code: None,
            });
        }
        if !self
            .access
            .holder_live(&**client, conn_tenant, conn_user, conn_identity, session_id)
            .await?
        {
            return Ok(LoadDecision::Fail {
                conn_id,
                user_id: msg_user,
                message_id,
                reason: REASON_TENANT_UNAVAILABLE.into(),
                last_error: None,
                cancel_code: None,
            });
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
        let bot_scope = match self
            .access
            .working_scope_for(&**client, &working_target)
            .await
        {
            Ok(scope) => scope,
            Err(OAuthError::Other(err)) => return Err(err),
            Err(_) => {
                return Ok(LoadDecision::Fail {
                    conn_id,
                    user_id: msg_user,
                    message_id,
                    reason: REASON_TENANT_UNAVAILABLE.into(),
                    last_error: None,
                    cancel_code: None,
                });
            }
        };
        let page_context = self
            .access
            .filter_page_context_for_scope(&**client, &bot_scope, stored_context)
            .await?;

        let sealed_value = match serde_json::from_slice::<Value>(&secret_bytes) {
            Ok(v) => v,
            Err(_) => {
                return Ok(LoadDecision::Fail {
                    conn_id,
                    user_id: msg_user,
                    message_id,
                    reason: "Push signing secret could not be read. Re-save the push address on AI Connect.".into(),
                    last_error: Some("Push signing secret could not be opened.".into()),
                    cancel_code: Some("push_secret_unreadable"),
                });
            }
        };
        let opened = match self.access.settings.open_owned(
            CHAT_PUSH_SECRET_OWNER,
            conn_tenant,
            conn_id,
            &sealed_value,
        ) {
            Ok(v) => v,
            Err(_) => {
                return Ok(LoadDecision::Fail {
                    conn_id,
                    user_id: msg_user,
                    message_id,
                    reason: "Push signing secret could not be read. Re-save the push address on AI Connect.".into(),
                    last_error: Some("Push signing secret could not be opened.".into()),
                    cancel_code: Some("push_secret_unreadable"),
                });
            }
        };
        let Some(secret) = opened.as_str().map(str::to_owned) else {
            return Ok(LoadDecision::Fail {
                conn_id,
                user_id: msg_user,
                message_id,
                reason: "Push signing secret is invalid. Rotate it on AI Connect.".into(),
                last_error: Some("Push signing secret is invalid.".into()),
                cancel_code: Some("push_secret_unreadable"),
            });
        };

        let policy = ConnectorPolicy::load(&self.access.settings, &**client).await?;
        let parsed = match url::Url::parse(&push_url) {
            Ok(u)
                if u.username().is_empty() && u.password().is_none() && u.fragment().is_none() =>
            {
                u
            }
            _ => {
                return Ok(LoadDecision::Fail {
                    conn_id,
                    user_id: msg_user,
                    message_id,
                    reason: "Push address is invalid.".into(),
                    last_error: Some("Push address is invalid.".into()),
                    cancel_code: Some("push_destination_refused"),
                });
            }
        };
        let (Some(host), Some(port)) = (
            parsed
                .host_str()
                .filter(|h| !h.is_empty())
                .map(str::to_owned),
            parsed.port_or_known_default(),
        ) else {
            return Ok(LoadDecision::Fail {
                conn_id,
                user_id: msg_user,
                message_id,
                reason: "Push address is invalid.".into(),
                last_error: Some("Push address is invalid.".into()),
                cancel_code: Some("push_destination_refused"),
            });
        };
        let scheme_ok = match parsed.scheme() {
            "https" => true,
            "http" => policy.allows_explicitly(&host, port),
            _ => false,
        };
        if !scheme_ok {
            return Ok(LoadDecision::Fail {
                conn_id,
                user_id: msg_user,
                message_id,
                reason: "Push address is not allowed by server policy.".into(),
                last_error: Some("Push address refused by server policy.".into()),
                cancel_code: Some("push_destination_refused"),
            });
        }

        Ok(LoadDecision::Send(Box::new(PushTarget {
            seq,
            message_id,
            conversation_id,
            tenant_id: msg_tenant,
            tenant_name,
            user_id: msg_user,
            conn_id,
            handle,
            body,
            created_at,
            scheduled,
            page_context,
            push_url,
            host,
            port,
            secret,
            policy,
        })))
    }

    async fn record_push_failure(
        &self,
        db: &mut Db,
        execution: &Execution,
        seq: i64,
        conn_id: i64,
        user_id: i64,
        message_id: &str,
        reason: &str,
        status_code: Option<i16>,
        last_error: Option<&str>,
    ) -> Result<()> {
        let tenant = execution.tenant();
        let client = db.get_mut().await?;
        let mut tx = execution
            .begin(client, "agent_chat.push.not_delivered")
            .await?;
        let still_queued = tx
            .sql()
            .query_opt(
                "SELECT 1 FROM core_agent_chat_messages \
                 WHERE seq=$1 AND tenant_id=$2 AND status='queued' FOR UPDATE",
                &[&seq, &tenant],
            )
            .await?
            .is_some();
        if !still_queued && last_error.is_none() && status_code.is_none() {
            tx.rollback().await?;
            return Ok(());
        }
        let msg_id_owned = message_id.to_owned();
        let ended = matches!(
            reason,
            REASON_TENANT_OFF
                | REASON_REVOKED
                | REASON_SWITCHED_OFF
                | REASON_TENANT_MOVED
                | REASON_TENANT_UNAVAILABLE
        );
        let reason_owned = reason.to_owned();
        let last_err_owned = last_error.map(str::to_owned);
        tx.mutate(move |sql| {
            Box::pin(async move {
                let mut changes = Vec::new();
                if still_queued {
                    let updated = sql
                        .query_opt(
                            "UPDATE core_agent_chat_messages \
                             SET failure_reason=$3, \
                                 status=CASE WHEN scheduled AND NOT $4 THEN 'queued' ELSE 'not_delivered' END, \
                                 ended_at=CASE WHEN scheduled AND NOT $4 THEN NULL ELSE now() END, \
                                 push_dispatched_at=CASE WHEN scheduled AND NOT $4 THEN NULL ELSE push_dispatched_at END \
                             WHERE seq=$1 AND tenant_id=$2 AND status='queued' \
                             RETURNING status",
                            &[&seq, &tenant, &reason_owned,&ended],
                        )
                        .await?;
                    if let Some(row) = updated {
                        changes.push(Change {
                            kind: "agent_chat_message".into(),
                            id: seq,
                            old: json!({"status": "queued"}),
                            new: json!({
                                "message_id": msg_id_owned,
                                "status": row.get::<_, String>(0),
                                "failure_reason": reason_owned,
                            }),
                        });
                    }
                }
                if last_err_owned.is_some() || status_code.is_some() {
                    sql.execute(
                        "UPDATE core_agent_connections \
                         SET chat_push_last_status=$2, chat_push_last_error=$3, chat_push_last_at=now() \
                         WHERE id=$1",
                        &[&conn_id, &status_code, &last_err_owned],
                    )
                    .await?;
                    if changes.is_empty() {
                        changes.push(Change {
                            kind: "agent_connection".into(),
                            id: conn_id,
                            old: Value::Null,
                            new: json!({
                                "chat_push_last_status": status_code,
                                "chat_push_last_error": last_err_owned,
                            }),
                        });
                    }
                }
                Ok(((), changes))
            })
        })
        .await?;
        let chat_changes = self.access.chat_changes.clone();
        let connections = self.access.connections.clone();
        tx.after_commit(move || {
            let change = bilibi_ui::page::Change {
                tenant,
                user: Some(user_id),
            };
            let _ = chat_changes.send(change.clone());
            let _ = connections.send(change);
        });
        tx.commit().await?;
        Ok(())
    }

    async fn note_transient_error(
        &self,
        db: &Db,
        conn_id: i64,
        status_code: Option<i16>,
        error: &str,
    ) {
        if let Ok(client) = db.get().await {
            let _ = client
                .execute(
                    "UPDATE core_agent_connections \
                     SET chat_push_last_status=$2, chat_push_last_error=$3, chat_push_last_at=now() \
                     WHERE id=$1",
                    &[&conn_id, &status_code, &error],
                )
                .await;
        }
    }

    async fn complete_delivered(
        &self,
        db: &mut Db,
        execution: &Execution,
        target: &PushTarget,
        status: u16,
    ) -> Outcome {
        let status_i16 = i16::try_from(status).unwrap_or(200);
        let client = match db.get_mut().await {
            Ok(c) => c,
            Err(_) => return Outcome::Retry("push_db_unavailable"),
        };
        let mut tx = match execution.begin(client, "agent_chat.push.deliver").await {
            Ok(tx) => tx,
            Err(Error::Conflict) => return Outcome::Retry("push_lease_lost"),
            Err(_) => return Outcome::Retry("push_db_unavailable"),
        };
        let seq = target.seq;
        let tenant = target.tenant_id;
        let conn_id = target.conn_id;
        let msg_id = target.message_id.clone();
        let res = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let row = sql
                        .query_opt(
                            "UPDATE core_agent_chat_messages \
                             SET status = CASE WHEN status='queued' THEN 'delivered' ELSE status END, \
                                 delivery_count = delivery_count + 1, \
                                 delivered_at = COALESCE(delivered_at, now()) \
                             WHERE seq=$1 AND tenant_id=$2 \
                             RETURNING status, delivery_count",
                            &[&seq, &tenant],
                        )
                        .await?;
                    sql.execute(
                        "UPDATE core_agent_connections \
                         SET chat_push_last_status=$2, chat_push_last_error=NULL, chat_push_last_at=now() \
                         WHERE id=$1",
                        &[&conn_id, &status_i16],
                    )
                    .await?;
                    let changes = match row {
                        Some(r) => vec![Change {
                            kind: "agent_chat_message".into(),
                            id: seq,
                            old: json!({"status": "queued"}),
                            new: json!({
                                "message_id": msg_id,
                                "status": r.get::<_, String>(0),
                                "delivery_count": r.get::<_, i32>(1),
                            }),
                        }],
                        None => vec![Change {
                            kind: "agent_connection".into(),
                            id: conn_id,
                            old: Value::Null,
                            new: json!({"chat_push_last_status": status_i16}),
                        }],
                    };
                    Ok(((), changes))
                })
            })
            .await;
        if res.is_err() {
            let _ = tx.rollback().await;
            return Outcome::Retry("push_deliver_update_failed");
        }
        let chat_changes = self.access.chat_changes.clone();
        let connections = self.access.connections.clone();
        let user_id = target.user_id;
        tx.after_commit(move || {
            let change = bilibi_ui::page::Change {
                tenant,
                user: Some(user_id),
            };
            let _ = chat_changes.send(change.clone());
            let _ = connections.send(change);
        });
        if tx.commit().await.is_err() {
            return Outcome::Retry("push_deliver_commit_failed");
        }
        Outcome::Completed
    }
}

impl QueueHandler for ChatPushHandler {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> QueueFuture<'a> {
        Box::pin(async move {
            let Some(seq) = args.get("message_seq").and_then(Value::as_i64) else {
                return Outcome::Cancel("invalid_message_seq");
            };
            let Some(scope) = execution.scope() else {
                return Outcome::Retry("push_missing_scope");
            };
            let target = match self.load_target(db, execution.tenant(), seq).await {
                Ok(LoadDecision::Send(target)) => target,
                Ok(LoadDecision::Done) => return Outcome::Completed,
                Ok(LoadDecision::Fail {
                    conn_id,
                    user_id,
                    message_id,
                    reason,
                    last_error,
                    cancel_code,
                }) => {
                    let _ = self
                        .record_push_failure(
                            db,
                            execution,
                            seq,
                            conn_id,
                            user_id,
                            &message_id,
                            &reason,
                            None,
                            last_error.as_deref(),
                        )
                        .await;
                    return match cancel_code {
                        Some(code) => Outcome::Cancel(code),
                        None => Outcome::Completed,
                    };
                }
                Err(_) => return Outcome::Retry("push_load_unavailable"),
            };

            // Release pooled DB connection before blocking DNS resolution (ADR 38).
            db.release();
            let policy = target.policy.clone();
            let host = target.host.clone();
            let port = target.port;
            let resolved = tokio::task::spawn_blocking(move || policy.resolve(&host, port)).await;
            let destination = match resolved {
                Ok(Ok(dest)) => dest,
                Ok(Err(_)) => {
                    let _ = self
                        .record_push_failure(
                            db,
                            execution,
                            target.seq,
                            target.conn_id,
                            target.user_id,
                            &target.message_id,
                            "Push address was refused by server policy.",
                            None,
                            Some("Push destination refused by server policy."),
                        )
                        .await;
                    return Outcome::Cancel("push_destination_refused");
                }
                Err(_) => return Outcome::Retry("push_resolver_failed"),
            };

            // Stamp push_dispatched_at before outbound HTTP so an immediate
            // synchronous chat_reply during the webhook POST is accepted.
            let still_queued = {
                let client = match db.get_mut().await {
                    Ok(c) => c,
                    Err(_) => return Outcome::Retry("push_db_unavailable"),
                };
                let mut tx = match execution.begin(client, "agent_chat.push.dispatch").await {
                    Ok(tx) => tx,
                    Err(Error::Conflict) => return Outcome::Retry("push_lease_lost"),
                    Err(_) => return Outcome::Retry("push_db_unavailable"),
                };
                let tenant = target.tenant_id;
                let msg_id_dispatch = target.message_id.clone();
                let current = match tx
                    .sql()
                    .query_opt(
                        "SELECT push_dispatched_at IS NOT NULL FROM core_agent_chat_messages \
                         WHERE seq=$1 AND tenant_id=$2 AND status='queued' FOR UPDATE",
                        &[&seq, &tenant],
                    )
                    .await
                {
                    Ok(row) => row,
                    Err(_) => {
                        let _ = tx.rollback().await;
                        return Outcome::Retry("push_dispatch_failed");
                    }
                };
                match current.map(|r| r.get::<_, bool>(0)) {
                    None => {
                        let _ = tx.rollback().await;
                        false
                    }
                    Some(true) => {
                        // Already stamped by a previous attempt.
                        let _ = tx.rollback().await;
                        true
                    }
                    Some(false) => {
                        let res = tx
                            .mutate(move |sql| {
                                Box::pin(async move {
                                    sql.execute(
                                        "UPDATE core_agent_chat_messages \
                                         SET push_dispatched_at = now() \
                                         WHERE seq=$1 AND tenant_id=$2 AND status='queued'",
                                        &[&seq, &tenant],
                                    )
                                    .await?;
                                    Ok((
                                        (),
                                        vec![Change {
                                            kind: "agent_chat_message".into(),
                                            id: seq,
                                            old: json!({"push_dispatched": false}),
                                            new: json!({
                                                "message_id": msg_id_dispatch,
                                                "push_dispatched": true,
                                            }),
                                        }],
                                    ))
                                })
                            })
                            .await;
                        match res {
                            Ok(()) => {
                                if tx.commit().await.is_err() {
                                    return Outcome::Retry("push_dispatch_commit_failed");
                                }
                                true
                            }
                            Err(_) => {
                                let _ = tx.rollback().await;
                                return Outcome::Retry("push_dispatch_failed");
                            }
                        }
                    }
                }
            };
            // Release DB connection before outbound HTTP call (ADR 38).
            db.release();
            if !still_queued {
                return Outcome::Completed;
            }

            let payload = json!({
                "event": "chat.message",
                "message_id": target.message_id,
                "conversation_id": target.conversation_id,
                "tenant_id": target.tenant_id,
                "tenant_name": target.tenant_name,
                "handle": target.handle,
                "text": target.body,
                "created_at": crate::confirmations::utc_rfc3339(target.created_at),
                "scheduled": target.scheduled,
                "page_context": target.page_context,
            });
            let Ok(body_bytes) = serde_json::to_vec(&payload) else {
                return Outcome::Cancel("push_payload_encode_failed");
            };
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let signature = sign_push_payload(
                target.secret.as_bytes(),
                ts,
                &target.message_id,
                &body_bytes,
            );
            let outgoing = Outgoing::post(&target.push_url)
                .header("Content-Type", "application/json")
                .header("Bilibi-Event", "chat.message")
                .header("Bilibi-Delivery", &target.message_id)
                .header("Bilibi-Timestamp", ts.to_string())
                .header("Bilibi-Signature", signature)
                .bytes(body_bytes)
                .pinned(&destination)
                .timeout(PUSH_TIMEOUT)
                .max_body_bytes(PUSH_MAX_RESPONSE_BYTES);
            let call = Call {
                system: "core/agent.chat_push".into(),
                operation: "chat.message".into(),
                provider: None,
                owner_type: Some("agent_connection".into()),
                owner_id: Some(target.conn_id),
                correlation_id: Some(target.message_id.clone()),
                retain_payload: false,
            };
            match self
                .access
                .integration
                .send(Origin::User(scope), &call, outgoing)
                .await
            {
                Ok(reply) if (200..=299).contains(&reply.status) => {
                    self.complete_delivered(db, execution, &target, reply.status)
                        .await
                }
                Ok(reply) if reply.status == 408 || reply.status == 429 || reply.status >= 500 => {
                    let code = i16::try_from(reply.status).ok();
                    let msg = format!("Push address returned HTTP {}.", reply.status);
                    self.note_transient_error(db, target.conn_id, code, &msg)
                        .await;
                    Outcome::Retry("push_delivery_transient")
                }
                Ok(reply) => {
                    let code = i16::try_from(reply.status).ok();
                    let reason = if (300..=399).contains(&reply.status) {
                        format!(
                            "Push address returned HTTP {} (redirects are not followed).",
                            reply.status
                        )
                    } else {
                        format!("Push address returned HTTP {}.", reply.status)
                    };
                    let _ = self
                        .record_push_failure(
                            db,
                            execution,
                            target.seq,
                            target.conn_id,
                            target.user_id,
                            &target.message_id,
                            &reason,
                            code,
                            Some(&reason),
                        )
                        .await;
                    Outcome::Cancel("push_http_rejected")
                }
                Err(Failure::Transport {
                    status: Some(status),
                    ..
                }) if (200..=299).contains(&status) => {
                    self.complete_delivered(db, execution, &target, status)
                        .await
                }
                Err(Failure::Transport { class, status, .. }) => {
                    let code = status.and_then(|s| i16::try_from(s).ok());
                    let msg = format!("Push delivery failed ({class}).");
                    if class == "redirect" {
                        let _ = self
                            .record_push_failure(
                                db,
                                execution,
                                target.seq,
                                target.conn_id,
                                target.user_id,
                                &target.message_id,
                                "Push address redirected (redirects are not followed).",
                                code,
                                Some(&msg),
                            )
                            .await;
                        Outcome::Cancel("push_redirect_refused")
                    } else {
                        self.note_transient_error(db, target.conn_id, code, &msg)
                            .await;
                        Outcome::Retry("push_delivery_transient")
                    }
                }
                Err(Failure::Invalid) => {
                    let _ = self
                        .record_push_failure(
                            db,
                            execution,
                            target.seq,
                            target.conn_id,
                            target.user_id,
                            &target.message_id,
                            "Push address is invalid or refused.",
                            None,
                            Some("Push address is invalid or refused."),
                        )
                        .await;
                    Outcome::Cancel("push_invalid_request")
                }
                Err(Failure::Unrecorded) => Outcome::Retry("push_delivery_unrecorded"),
            }
        })
    }
}

pub(crate) struct ChatPushEnding {
    pub access: Arc<AgentAccess>,
}

impl Ending for ChatPushEnding {
    fn ended<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        job: &'a Ended,
    ) -> EndingFuture<'a> {
        Box::pin(async move {
            let Some(seq) = job.args.get("message_seq").and_then(Value::as_i64) else {
                return Ok(());
            };
            let tenant = scope.tenant();
            let Some(row) = tx
                .sql()
                .query_opt(
                    "SELECT id, user_id FROM core_agent_chat_messages \
                     WHERE seq=$1 AND tenant_id=$2 AND status='queued' FOR UPDATE",
                    &[&seq, &tenant],
                )
                .await?
            else {
                return Ok(());
            };
            let msg_id: String = row.get(0);
            let user_id: i64 = row.get(1);
            let reason = match job.state {
                State::Discarded => {
                    "Push delivery failed after several attempts. Check the push address on AI Connect."
                }
                _ => "Push delivery could not be completed.",
            };
            let msg_id_mut = msg_id.clone();
            tx.mutate(move |sql| {
                Box::pin(async move {
                    let updated = sql
                        .query_opt(
                            "UPDATE core_agent_chat_messages \
                             SET failure_reason=$3, \
                                 status=CASE WHEN scheduled THEN 'queued' ELSE 'not_delivered' END, \
                                 ended_at=CASE WHEN scheduled THEN NULL ELSE now() END, \
                                 push_dispatched_at=CASE WHEN scheduled THEN NULL ELSE push_dispatched_at END \
                             WHERE seq=$1 AND tenant_id=$2 AND status='queued' RETURNING status",
                            &[&seq, &tenant, &reason],
                        )
                        .await?;
                    let changes = if let Some(row) = updated {
                        vec![Change {
                            kind: "agent_chat_message".into(),
                            id: seq,
                            old: json!({"status": "queued"}),
                            new: json!({
                                "message_id": msg_id_mut,
                                "status": row.get::<_, String>(0),
                                "failure_reason": reason,
                            }),
                        }]
                    } else {
                        Vec::new()
                    };
                    Ok(((), changes))
                })
            })
            .await?;
            let chat_changes = self.access.chat_changes.clone();
            tx.after_commit(move || {
                let _ = chat_changes.send(bilibi_ui::page::Change {
                    tenant,
                    user: Some(user_id),
                });
            });
            Ok(())
        })
    }
}
