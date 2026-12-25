//! AI Chat transport: `chat_next` (wait, acknowledge, deliver) and
//! `chat_reply`, with the delivery and tenant checks they share (ADR 40).
//! The staff-side facade is `chat.rs`; shutoff is `chat_shutoff.rs`.
use crate::chat::{
    db_err, pg_err, random_hex_id, CHAT_NOTIFY_CHANNEL, CHAT_REPLIES_PER_MINUTE, MAX_MESSAGE_CHARS,
    MAX_REPLIES_PER_MESSAGE, REASON_SWITCHED_OFF, REASON_TENANT_MOVED, REASON_TENANT_OFF,
    REASON_TENANT_UNAVAILABLE,
};
use crate::{tenant_switch, AgentAccess, OAuthError};
use bilibi_agent_api::{
    valid_chat_id, ChatError, ChatFuture, ChatNextInput, ChatRefusal, ChatReplyInput, ChatTransport,
};
use bilibi_database::{Change, Db, Notice};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant, SystemTime},
};
use tokio_postgres::GenericClient;

/// Maximum message IDs accepted in one `chat_next` `ack` list.
const MAX_ACK_IDS: usize = 100;

impl AgentAccess {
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
                409,
                "tenant_unavailable",
                REASON_TENANT_UNAVAILABLE,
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
                REASON_TENANT_UNAVAILABLE,
            ))),
            Err(OAuthError::Other(err)) => Err(ChatError::Backend(err)),
            Err(_) => Err(ChatError::Unauthorized),
        }
    }

    async fn peek_open_staff(
        &self,
        db: &Db,
        scope: &Scope,
        conn_id: i64,
        skip_ids: &[String],
    ) -> std::result::Result<bool, ChatError> {
        let client = db.get().await.map_err(db_err)?;
        let found = client
            .query_opt(
                "SELECT 1 FROM core_agent_chat_messages \
                 WHERE connection_id=$1 AND tenant_id=$2 AND user_id=$3 \
                   AND direction='staff' AND status IN ('queued','delivered') \
                   AND erased_at IS NULL AND NOT (id = ANY($4)) \
                 LIMIT 1",
                &[&conn_id, &scope.tenant(), &scope.user(), &skip_ids],
            )
            .await
            .map_err(pg_err)?;
        Ok(found.is_some())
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
                "SELECT m.seq, m.id, m.conversation_id, m.body, m.status, \
                        m.delivery_count, m.created_at, m.page_context, m.scheduled \
                 FROM core_agent_chat_messages m \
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
            tx.rollback().await.map_err(ChatError::Backend)?;
            return Ok(Vec::new());
        }
        let mut items = Vec::with_capacity(rows.len());
        let mut updates = Vec::with_capacity(rows.len());
        for row in rows {
            let seq: i64 = row.get(0);
            let id: String = row.get(1);
            let conversation_id: String = row.get(2);
            let body: String = row.get(3);
            let old_status: String = row.get(4);
            let old_count: i32 = row.get(5);
            let created_at: SystemTime = row.get(6);
            let stored_context: Option<Value> = row.get(7);
            let page_context = self
                .filter_page_context_for_scope(tx.sql(), scope, stored_context)
                .await
                .map_err(ChatError::Backend)?;
            let new_count = old_count.saturating_add(1);
            updates.push((seq, id.clone(), old_status, new_count));
            items.push(json!({
                "message_id": id,
                "conversation_id": conversation_id,
                "text": body,
                "created_at": crate::confirmations::utc_rfc3339(created_at),
                "delivery_count": new_count,
                "redelivered": new_count > 1,
                "page_context": page_context,
                "scheduled": row.get::<_,bool>(8),
            }));
        }
        tx.mutate(move |sql| {
            Box::pin(async move {
                let mut changes = Vec::with_capacity(updates.len());
                for (seq, id, old_status, new_count) in updates {
                    sql.execute(
                        "UPDATE core_agent_chat_messages \
                         SET status='delivered', failure_reason=NULL, delivery_count=$2, delivered_at=COALESCE(delivered_at, now()) \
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
                    "SELECT seq, tenant_id, status, delivered_at IS NOT NULL, push_dispatched_at IS NOT NULL \
                     FROM core_agent_chat_messages \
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
            let status: String = row.get(2);
            if msg_tenant != tenant {
                return Err(ChatError::Refusal(ChatRefusal::new(
                    409,
                    "tenant_moved",
                    "This connection now works in a different tenant than that chat message.",
                )));
            }
            let was_delivered: bool = row.get(3);
            let push_dispatched: bool = row.get(4);
            if (status == "queued" && !push_dispatched)
                || (status == "not_delivered" && !was_delivered)
            {
                return Err(ChatError::Refusal(ChatRefusal::new(
                    409,
                    "undelivered_message",
                    "You can only acknowledge a message after it has been delivered.",
                )));
            }
            if status == "delivered" || (status == "queued" && push_dispatched) {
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
                             SET status='read', \
                                 delivered_at=COALESCE(delivered_at, now()), \
                                 delivery_count=GREATEST(delivery_count, 1), \
                                 acked_at=COALESCE(acked_at, now()) \
                             WHERE seq=$1 AND tenant_id=$2 AND status IN ('delivered','queued')",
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

impl AgentAccess {
    /// How many staff chat messages wait for the calling connection in
    /// `scope.tenant()`: queued, not yet collected by `chat_next`. The edge
    /// adds this count (never message text) to the answer of every other
    /// `/mcp` and `/api/v1` call, so a busy bot collects the message without
    /// polling. Best effort: a failed count is zero, so it can never fail the
    /// call it rides on.
    pub async fn chat_waiting(&self, db: &Db, scope: &Scope) -> i64 {
        let Some(agent) = scope.agent() else {
            return 0;
        };
        let Ok(client) = db.get().await else {
            return 0;
        };
        client
            .query_one(
                "SELECT count(*) FROM core_agent_chat_messages \
                 WHERE connection_id=$1 AND tenant_id=$2 AND user_id=$3 \
                   AND direction='staff' AND status='queued' AND erased_at IS NULL",
                &[&agent.connection(), &scope.tenant(), &scope.user()],
            )
            .await
            .map_or(0, |row| row.get(0))
    }

    /// Stamps `chat_heard_at` when this connection calls `chat_next`.
    /// Throttled to once per 20 seconds. Wakes the chat page only when the
    /// app enters the listening window ([`crate::chat::CHAT_LISTENING`]).
    async fn note_chat_heard(
        &self,
        db: &mut Db,
        scope: &Scope,
        conn_id: i64,
    ) -> std::result::Result<(), ChatError> {
        let entered = {
            let client = db.get().await.map_err(db_err)?;
            client
                .query_opt(
                    "UPDATE core_agent_connections AS c \
                        SET chat_heard_at = now() \
                       FROM (SELECT chat_heard_at AS was FROM core_agent_connections WHERE id = $1) AS prior \
                      WHERE c.id = $1 \
                        AND (prior.was IS NULL OR prior.was < now() - interval '20 seconds') \
                    RETURNING prior.was IS NULL OR prior.was < now() - interval '90 seconds'",
                    &[&conn_id],
                )
                .await
                .map_err(pg_err)?
                .map(|row| row.get(0))
        };
        if entered == Some(true) {
            let _ = self.chat_changes.send(bilibi_ui::page::Change {
                tenant: scope.tenant(),
                user: Some(scope.user()),
            });
        }
        Ok(())
    }
}

/// One `chat_next` answer. It names the tenant the connection works in, so
/// the bot knows where each message comes from and where it acts.
fn chat_answer(scope: &Scope, messages: Vec<Value>, acked: &[String], timed_out: bool) -> Value {
    json!({
        "messages": messages,
        "acked": acked,
        "timed_out": timed_out,
        "tenant_id": scope.tenant(),
        "tenant_name": scope.tenant_name,
    })
}

impl AgentAccess {
    /// The calm answer for a `chat_next` call whose connection moved to
    /// another tenant while it waited (a chat message sent from there, or a
    /// tenant switch): no messages, the new tenant, and what to do next.
    /// `None` when the connection still works in `scope.tenant()` or is no
    /// longer switched on, so the original refusal stands.
    async fn moved_answer(&self, db: &Db, scope: &Scope, acked: &[String]) -> Option<Value> {
        let connection = scope.agent()?.connection();
        let client = db.get().await.ok()?;
        let row = client
            .query_opt(
                "SELECT t.id, t.name FROM core_agent_connections c \
                 JOIN tenants t ON t.id = COALESCE(c.acting_tenant_id, c.tenant_id) \
                 WHERE c.id = $1 AND c.revoked_at IS NULL AND c.enabled_session_id IS NOT NULL",
                &[&connection],
            )
            .await
            .ok()??;
        let tenant: i64 = row.get(0);
        if tenant == scope.tenant() {
            return None;
        }
        let name: String = row.get(1);
        Some(json!({
            "messages": [],
            "acked": acked,
            "timed_out": false,
            "tenant_changed": true,
            "tenant_id": tenant,
            "tenant_name": name,
            "note": format!("This connection now works in {name}. Call chat_next again to collect messages there, and act in {name} from now on. Tell the person if this changes work in progress."),
        }))
    }

    async fn next_in(
        &self,
        db: &mut Db,
        scope: &Scope,
        input: ChatNextInput,
        acked: &mut Vec<String>,
    ) -> std::result::Result<Value, ChatError> {
        {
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
            let conn_id = scope.agent().ok_or(ChatError::Forbidden)?.connection();
            if input.ack.is_empty() {
                let client = db.get().await.map_err(db_err)?;
                self.check_agent_chat_ready(&**client, scope).await?;
            } else {
                *acked = self.ack_messages(db, scope, conn_id, &input.ack).await?;
            }
            let acked: &[String] = acked;
            let first = if self.peek_open_staff(db, scope, conn_id, acked).await? {
                self.try_deliver_batch(db, scope, conn_id, acked, limit)
                    .await?
            } else {
                Vec::new()
            };
            // A poll is a measurement of whether the bot is listening, not a
            // business write, so it stays outside MutationBoundary (as the AI
            // interaction log does) and does not add an audit row per wait.
            self.note_chat_heard(db, scope, conn_id).await?;
            if !first.is_empty() || !acked.is_empty() || input.wait_seconds == 0 {
                return Ok(chat_answer(scope, first, acked, false));
            }
            // Ensure the session-end listener is running so ending a browser
            // session immediately wakes waiting chat_next calls.
            self.ensure_session_bridge();
            // Subscribe to PostgreSQL LISTEN/NOTIFY BEFORE re-checking DB so no
            // commit between the check and the wait is missed, then release the
            // pooled DB connection while waiting (ADR 38).
            let Some(notifications) = self.notifications.as_ref() else {
                return Ok(chat_answer(scope, Vec::new(), acked, true));
            };
            let mut sub = notifications
                .subscribe(CHAT_NOTIFY_CHANNEL)
                .await
                .map_err(ChatError::Backend)?;
            {
                let client = db.get().await.map_err(db_err)?;
                let _ = self.check_agent_chat_ready(&**client, scope).await?;
            }
            let second = if self.peek_open_staff(db, scope, conn_id, acked).await? {
                self.try_deliver_batch(db, scope, conn_id, acked, limit)
                    .await?
            } else {
                Vec::new()
            };
            if !second.is_empty() {
                return Ok(chat_answer(scope, second, acked, false));
            }
            db.release();
            let conn_tag = format!("conn:{conn_id}");
            let tenant_tag = format!("tenant:{}", scope.tenant());
            let deadline = Instant::now() + Duration::from_secs(input.wait_seconds.min(25));
            loop {
                let now = Instant::now();
                if now >= deadline {
                    return Ok(chat_answer(scope, Vec::new(), acked, true));
                }
                let remaining = deadline.saturating_duration_since(now);
                match tokio::time::timeout(remaining, sub.next()).await {
                    Err(_) => {
                        return Ok(chat_answer(scope, Vec::new(), acked, true));
                    }
                    Ok(None) => {
                        return Ok(chat_answer(scope, Vec::new(), acked, true));
                    }
                    Ok(Some(Notice::Payload(payload)))
                        if payload != conn_tag && payload != tenant_tag =>
                    {
                        continue;
                    }
                    Ok(Some(Notice::Payload(_) | Notice::Refresh)) => {
                        {
                            let client = db.get().await.map_err(db_err)?;
                            let _ = self.check_agent_chat_ready(&**client, scope).await?;
                        }
                        let delivered = if self.peek_open_staff(db, scope, conn_id, acked).await? {
                            self.try_deliver_batch(db, scope, conn_id, acked, limit)
                                .await?
                        } else {
                            Vec::new()
                        };
                        if !delivered.is_empty() {
                            return Ok(chat_answer(scope, delivered, acked, false));
                        }
                        db.release();
                    }
                }
            }
        }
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
            let mut acked = Vec::new();
            match self.next_in(db, scope, input, &mut acked).await {
                Err(ChatError::Refusal(refusal)) if refusal.code == "tenant_moved" => {
                    match self.moved_answer(db, scope, &acked).await {
                        Some(answer) => Ok(answer),
                        None => Err(ChatError::Refusal(refusal)),
                    }
                }
                // A wait that ends empty may have outlived a move (not every
                // move wakes a waiting chat_next), so it names the tenant the
                // connection works in now, never the one it started in.
                Ok(answer) if answer["messages"].as_array().is_some_and(Vec::is_empty) => {
                    Ok(self.moved_answer(db, scope, &acked).await.unwrap_or(answer))
                }
                other => other,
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
                    "SELECT seq, conversation_id, tenant_id, user_id, direction, status, \
                            delivered_at IS NOT NULL, push_dispatched_at IS NOT NULL, scheduled \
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
            let status: String = row.get(5);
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
            let was_delivered: bool = row.get(6);
            let push_dispatched: bool = row.get(7);
            if direction != "staff"
                || status == "not_delivered"
                || (status == "queued" && !push_dispatched)
            {
                return Err(ChatError::Refusal(ChatRefusal::new(
                    409,
                    "undelivered_message",
                    if status == "not_delivered" && was_delivered {
                        "That message was ended before this reply, so it can no longer be answered."
                    } else {
                        "You can only reply to a message that has been delivered to this connection."
                    },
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
            if row.get::<_, bool>(8) && reply_count == 0 && !input.quiet {
                self.notices
                    .notify(
                        &mut tx,
                        scope,
                        &[msg_user],
                        &bilibi_notifications::Notice::new("Your AI replied to a saved request")
                            .url(format!("/ai/chat/{conv_id}")),
                    )
                    .await?;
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
                             delivered_at=COALESCE(delivered_at, now()), \
                             delivery_count=GREATEST(delivery_count, 1), \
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
                "tenant_id": scope.tenant(),
                "tenant_name": scope.tenant_name,
            }))
        })
    }

    fn check_chat_commit<'a>(
        &'a self,
        db: &'a Db,
        scope: &'a Scope,
        message: Option<&'a str>,
    ) -> ChatFuture<'a, ()> {
        Box::pin(async move {
            let agent = scope.agent().ok_or(ChatError::Forbidden)?;
            let client = db.get().await.map_err(db_err)?;
            // Older hosts can omit the message id. Do not let that turn a
            // collected request into permission to commit unattended.
            let scheduled = client.query_opt(
                "SELECT 1 FROM core_agent_chat_messages WHERE tenant_id=$1 AND user_id=$2 AND connection_id=$3 AND scheduled
                 AND (id=$4 OR ($4 IS NULL AND (status IN ('delivered','read') OR (status='queued' AND push_dispatched_at IS NOT NULL)))) LIMIT 1",
                &[&scope.tenant(),&scope.user(),&agent.connection(),&message]).await.map_err(pg_err)?;
            if scheduled.is_some() {
                return Err(ChatError::Refusal(ChatRefusal::new(409,"scheduled_review_required","Leave a review with review_entries and reply with the link. A person must save it.")));
            }
            Ok(())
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
