//! Shutoff and orphan cleanup for AI Chat: marks queued staff messages
//! `not_delivered` when an app is switched off, revoked, moved, or its
//! session ends (ADR 40). The transport is `chat_transport.rs`, the staff
//! facade `chat.rs`.
use crate::chat::{
    CHAT_NOTIFY_CHANNEL, REASON_REVOKED, REASON_SESSION_ENDED, REASON_SWITCHED_OFF,
    REASON_TENANT_MOVED,
};
use crate::AgentAccess;
use bilibi_database::{Change, Db, Result};
use bilibi_tenancy::Scope;
use serde_json::json;
use tokio_postgres::GenericClient;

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
    pub(crate) async fn fail_orphaned_chat_messages(
        &self,
        db: &mut Db,
        scope: &Scope,
    ) -> Result<()> {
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
