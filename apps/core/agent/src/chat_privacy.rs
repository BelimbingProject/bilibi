//! Personal-data store and scheduled tenant retention for AI Connect chat
//! messages (`core_agent_chat_messages`).
//!
//! Message text stays out of audit and the exchange log, and is subject to
//! data-subject access/erasure requests, legal holds, and the per-tenant
//! retention setting `agent_chat.retention_days` (default 90 days).
use crate::{chat::CHAT_RETENTION_DAYS, AgentAccess};
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_personal_data::{
    Action, Candidate, Disclosure, Erased, Erasure, Exported, Handler, HandlerFuture, Holds, Kept,
    KindCount, Located, PersonalData, RecordKind, Subject, ERASED, MAX_CANDIDATES, PERSONAL_DATA,
    RECORD_KINDS,
};
use bilibi_queue::{
    Execution, Handler as QueueHandler, HandlerBinding, HandlerFuture as QueueFuture, Outcome,
    Worker, CAPABILITY_POLICIES, HANDLERS, WORKERS,
};
use bilibi_schedule::{
    worker, Definition, Misfire, Overlap, Reach, Schedule, DEFINITIONS, EXECUTE, TENANT_POLICY,
};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_postgres::Client;

pub const KIND: &str = "core/agent.chat_message";
const RETENTION_WORKER: &str = "core/agent-chat-retention";
pub(crate) const RETENTION_SERVICE: &str = "core/agent.chat_retention";
const BATCH: i64 = 5_000;
const BATCHES: usize = 100;

macro_rules! provenance {
    () => {
        Provenance {
            module: "core/agent",
            source: file!(),
            line: line!(),
        }
    };
}

fn matching() -> &'static str {
    "tenant_id=$1 AND erased_at IS NULL AND (body ILIKE ANY($2) OR regexp_replace(body,'[^0-9]','','g') LIKE ANY($3))"
}

struct ChatStore;
static CHAT_STORE: ChatStore = ChatStore;

impl Handler for ChatStore {
    fn locate<'a>(
        &'a self,
        client: &'a tokio_postgres::Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
    ) -> HandlerFuture<'a, Located> {
        Box::pin(async move {
            let client = client.client();
            let (emails, phones) = subject.patterns();
            if emails.is_empty() && phones.is_empty() {
                return Ok(Located::default());
            }
            let count: i64 = client
                .query_one(
                    &format!(
                        "SELECT count(*) FROM core_agent_chat_messages WHERE {}",
                        matching()
                    ),
                    &[&scope.tenant(), &emails, &phones],
                )
                .await?
                .get(0);
            let rows = client
                .query(
                    &format!(
                        "SELECT seq, direction, status, to_char(created_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI') \
                         FROM core_agent_chat_messages WHERE {} ORDER BY seq LIMIT $4",
                        matching()
                    ),
                    &[&scope.tenant(), &emails, &phones, &(MAX_CANDIDATES as i64 + 1)],
                )
                .await?;
            let candidates = rows
                .iter()
                .take(MAX_CANDIDATES)
                .map(|row| Candidate {
                    kind: KIND.into(),
                    id: row.get::<_, i64>(0).to_string(),
                    summary: format!(
                        "AI chat message {} ({}, {}), {} UTC",
                        row.get::<_, i64>(0),
                        row.get::<_, String>(1),
                        row.get::<_, String>(2),
                        row.get::<_, String>(3),
                    ),
                })
                .collect();
            Ok(Located {
                kinds: vec![KindCount {
                    kind: KIND.into(),
                    by_person: 0,
                    by_identifier: count,
                }],
                candidates,
                truncated: rows.len() > MAX_CANDIDATES,
            })
        })
    }

    fn export<'a>(
        &'a self,
        client: &'a Client,
        scope: &'a Scope,
        subject: &'a Subject,
        grant: &'a Disclosure,
    ) -> HandlerFuture<'a, Exported> {
        Box::pin(async move {
            grant.check_subject(scope, subject)?;
            let ids = subject.confirmed_ids(KIND);
            if ids.is_empty() {
                return Ok(Exported::default());
            }
            let rows = client
                .query(
                    "SELECT seq, id, conversation_id, direction, status, body, created_at::text \
                     FROM core_agent_chat_messages \
                     WHERE tenant_id=$1 AND seq=ANY($2) AND erased_at IS NULL \
                     ORDER BY seq",
                    &[&scope.tenant(), &ids],
                )
                .await?;
            let messages: Vec<Value> = rows
                .iter()
                .map(|row| {
                    json!({
                        "seq": row.get::<_, i64>(0),
                        "message_id": row.get::<_, String>(1),
                        "conversation_id": row.get::<_, String>(2),
                        "direction": row.get::<_, String>(3),
                        "status": row.get::<_, String>(4),
                        "body": row.get::<_, String>(5),
                        "created_at": row.get::<_, String>(6),
                    })
                })
                .collect();
            Ok(Exported {
                records: json!({"ai_chat_messages": messages}),
                files: Vec::new(),
            })
        })
    }

    fn erase<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
        grant: &'a Erasure,
        holds: &'a Holds,
    ) -> HandlerFuture<'a, Erased> {
        Box::pin(async move {
            grant.check_subject(scope, subject)?;
            let mut erased = Erased::default();
            let ids = subject.confirmed_ids(KIND);
            if ids.is_empty() {
                return Ok(erased);
            }
            let tenant = scope.tenant();
            let rows: Vec<i64> = tx
                .sql()
                .query(
                    "SELECT seq FROM core_agent_chat_messages \
                     WHERE tenant_id=$1 AND seq=ANY($2) AND erased_at IS NULL \
                     ORDER BY seq FOR UPDATE",
                    &[&tenant, &ids],
                )
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect();
            let held = holds.records(tx.sql(), grant, KIND, &rows).await?;
            let mut erase = Vec::new();
            for seq in rows {
                match held.get(&seq) {
                    Some(hold) => erased.kept.push(Kept::held(KIND, seq, *hold)),
                    None => erase.push(seq),
                }
            }
            if erase.is_empty() {
                return Ok(erased);
            }
            let count = erase.len() as i64;
            tx.mutate(move |sql| {
                Box::pin(async move {
                    let rows = sql
                        .query(
                            "UPDATE core_agent_chat_messages \
                             SET body=$3, \
                                 status=CASE WHEN status='queued' THEN 'not_delivered' ELSE status END, \
                                 failure_reason=CASE WHEN status='queued' THEN 'Erased by privacy request.' ELSE failure_reason END, \
                                 ended_at=CASE WHEN status='queued' THEN clock_timestamp() ELSE ended_at END, \
                                 erased_at=clock_timestamp() \
                             WHERE tenant_id=$1 AND seq=ANY($2) RETURNING seq",
                            &[&tenant, &erase, &ERASED],
                        )
                        .await?;
                    let changes = rows
                        .iter()
                        .map(|row| Change {
                            kind: KIND.into(),
                            id: row.get(0),
                            old: json!({"chat_message": "kept"}),
                            new: json!({"erased": true}),
                        })
                        .collect();
                    Ok(((), changes))
                })
            })
            .await?;
            erased.count(KIND, Action::Anonymised, count);
            Ok(erased)
        })
    }
}

inventory::submit! { Contribution::new(PERSONAL_DATA, "core/agent.chat", provenance!(), &PersonalData {
    label: "AI chat messages",
    kinds: &[KIND],
    person_subjects: &[],
    handler: &CHAT_STORE,
}) }
inventory::submit! { Contribution::new(RECORD_KINDS, KIND, provenance!(), &RecordKind {
    kind: KIND,
    fields: &[],
    subject_identifier: false,
    person: false,
}) }

fn no_arguments(args: Value) -> Result<Value> {
    match args.as_object() {
        Some(object) if object.is_empty() => Ok(args),
        _ => Err(Error::Invalid),
    }
}

inventory::submit! { Contribution::new(WORKERS, RETENTION_WORKER, provenance!(), &Worker { max_attempts: 5, validate: |args| worker::validate(args, no_arguments) }) }
inventory::submit! { Contribution::new(HANDLERS, RETENTION_WORKER, provenance!(), &HandlerBinding { service: RETENTION_SERVICE, capability: EXECUTE }) }
inventory::submit! { Contribution::new(CAPABILITY_POLICIES, RETENTION_WORKER, provenance!(), &TENANT_POLICY) }
inventory::submit! { Contribution::new(DEFINITIONS, "core/agent.chat_retention", provenance!(), &Definition {
    name: "Delete expired AI chat messages",
    expression: "45 3 * * *",
    timezone: "Etc/UTC",
    task_name: "Core Agent chat message retention",
    worker: RETENTION_WORKER,
    args: || json!({}),
    overlap: Overlap::Forbid,
    misfire: Misfire::Coalesce,
    reach: Reach::EachTenant,
    owner_route: None,
}) }

impl AgentAccess {
    /// Deletes chat messages in `scope.tenant()` older than the tenant's
    /// `agent_chat.retention_days` setting (default 90 days) in bounded
    /// batches, and removes conversations that have no remaining messages and
    /// are themselves older than the retention period.
    pub async fn prune_chat_messages(&self, db: &Db, scope: &Scope) -> Result<u64> {
        let client = db.get().await?;
        let days = self
            .settings
            .get_tenant(&**client, scope.tenant(), CHAT_RETENTION_DAYS)
            .await?
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(90)
            .clamp(1, 3650);
        let mut deleted = 0u64;
        for _ in 0..BATCHES {
            let batch = client
                .execute(
                    "DELETE FROM core_agent_chat_messages \
                     WHERE seq IN ( \
                         SELECT seq FROM core_agent_chat_messages \
                         WHERE tenant_id=$1 AND created_at < now() - make_interval(days => $2) \
                         ORDER BY created_at ASC LIMIT $3 \
                     )",
                    &[&scope.tenant(), &days, &BATCH],
                )
                .await?;
            deleted += batch;
            if batch < BATCH as u64 {
                break;
            }
        }
        let _ = client
            .execute(
                "DELETE FROM core_agent_chat_conversations c \
                 WHERE c.tenant_id=$1 \
                   AND c.updated_at < now() - make_interval(days => $2) \
                   AND NOT EXISTS (SELECT 1 FROM core_agent_chat_messages m WHERE m.conversation_id=c.id)",
                &[&scope.tenant(), &days],
            )
            .await?;
        Ok(deleted)
    }
}

pub(crate) struct ChatRetention {
    pub schedule: Arc<Schedule>,
    pub access: Arc<AgentAccess>,
}

impl QueueHandler for ChatRetention {
    fn perform<'a>(
        &'a self,
        db: &'a mut Db,
        execution: &'a Execution,
        args: Value,
    ) -> QueueFuture<'a> {
        Box::pin(self.schedule.run(db, execution, args, async |db, _| {
            let Some(scope) = execution.scope() else {
                return Outcome::Retry("agent_chat_retention_missing_scope");
            };
            match self.access.prune_chat_messages(db, scope).await {
                Ok(_) => Outcome::Completed,
                Err(_) => Outcome::Retry("agent_chat_retention_unavailable"),
            }
        }))
    }
}
