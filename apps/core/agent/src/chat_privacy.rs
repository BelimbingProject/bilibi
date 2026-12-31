//! Personal-data store and scheduled tenant retention for AI Connect chat
//! messages (`core_agent_chat_messages`) and conversation titles
//! (`core_agent_chat_conversations`).
//!
//! Message text stays out of audit and the exchange log. Both are subject to
//! data-subject access/erasure requests, legal holds, and the per-tenant
//! retention setting `agent_chat.retention_days` (default 90 days).
use crate::{chat::CHAT_RETENTION_DAYS, AgentAccess};
use bilibi_database::{Change, Context, Db, Error, MutationTransaction, Result};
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
use bilibi_records::Records;
use bilibi_schedule::{
    worker, Definition, Misfire, Overlap, Reach, Schedule, DEFINITIONS, EXECUTE, TENANT_POLICY,
};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio_postgres::{Client, GenericClient};

pub const KIND: &str = "core/agent.chat_message";
pub const CONVERSATION_KIND: &str = "core/agent.chat_conversation";
const REQUEST_KIND: &str = "core/agent.standing_request";
const RETENTION_WORKER: &str = "core/agent-chat-retention";
pub(crate) const RETENTION_SERVICE: &str = "core/agent.chat_retention";
const EXPIRED_TITLE: &str = "[expired]";
const BATCH: i64 = 500;
const BATCHES: usize = 200;

macro_rules! provenance {
    () => {
        Provenance {
            module: "core/agent",
            source: file!(),
            line: line!(),
        }
    };
}

/// Whether a message is about the person `$n` or a contact merged into them.
fn about_person(n: usize) -> String {
    let survivors = Records::survivors_sql();
    format!(
        "(about_kind IS NOT DISTINCT FROM 'person' AND (about_id=${n}::bigint::text OR about_id IN \
         (SELECT r.from_id FROM ({survivors}) r WHERE r.tenant_id=$1 AND r.kind='person' AND r.to_id=${n}::bigint::text)))"
    )
}

const LIVE: &str = "erased_at IS NULL";

/// Messages `m` an erasure still acts on: live ones, and erased ones whose text
/// a held title still copies.
fn erasable() -> String {
    format!(
        "({LIVE} OR EXISTS (SELECT 1 FROM core_agent_chat_conversations c WHERE c.title_derived AND {TITLE_SOURCE}))"
    )
}

/// The messages about the person `$2` and the replies to them, among `state`.
fn linked(state: &str) -> String {
    format!("tenant_id=$1 AND {state} AND {}", about_person(2))
}

/// Messages about the records `$3` of kind `$2`, or about one merged into them,
/// and the replies to them, among `state`.
fn about_records(state: &str) -> String {
    let survivors = Records::survivors_sql();
    format!(
        "tenant_id=$1 AND {state} AND about_kind=$2 AND (about_id=ANY($3) OR about_id IN \
         (SELECT r.from_id FROM ({survivors}) r WHERE r.tenant_id=$1 AND r.kind=$2 AND r.to_id=ANY($3)))"
    )
}

/// The export entries of the messages `ids`, oldest first.
async fn exported_messages(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    ids: &[i64],
) -> Result<Vec<Value>> {
    Ok(client
        .query(
            "SELECT seq, id, conversation_id, direction, status, body, created_at::text, page_context \
             FROM core_agent_chat_messages \
             WHERE tenant_id=$1 AND seq=ANY($2) AND erased_at IS NULL \
             ORDER BY seq",
            &[&tenant, &ids],
        )
        .await?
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
                "page_context": row.get::<_, Option<Value>>(7),
            })
        })
        .collect())
}

/// The messages a request acts on: those about its person, and those the
/// operator confirmed.
async fn message_ids(
    client: &(impl GenericClient + Sync),
    scope: &Scope,
    subject: &Subject,
    state: &str,
) -> Result<Vec<i64>> {
    let mut ids = subject.confirmed_ids(KIND);
    ids.extend(
        client
            .query(
                &format!(
                    "SELECT seq FROM core_agent_chat_messages m WHERE {}",
                    linked(state)
                ),
                &[&scope.tenant(), &subject.person.get()],
            )
            .await?
            .iter()
            .map(|row| row.get::<_, i64>(0)),
    );
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

/// Messages that match only an email or phone number, not those about `$4`.
fn matching() -> String {
    format!(
        "tenant_id=$1 AND erased_at IS NULL AND NOT {} \
         AND (body ILIKE ANY($2) OR regexp_replace(body,'[^0-9]','','g') LIKE ANY($3))",
        about_person(4)
    )
}

fn title_matching() -> &'static str {
    "tenant_id=$1 AND (title ILIKE ANY($2) OR regexp_replace(title,'[^0-9]','','g') LIKE ANY($3))"
}

/// Joins conversation `c` to the message `m` its derived title copies: one
/// transaction creates both, so they share `created_at`.
const TITLE_SOURCE: &str =
    "m.tenant_id=c.tenant_id AND m.conversation_id=c.id AND m.created_at=c.created_at";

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
            let person = subject.person.get();
            let linked: i64 = client
                .query_one(
                    &format!(
                        "SELECT count(*) FROM core_agent_chat_messages WHERE {}",
                        linked(LIVE)
                    ),
                    &[&scope.tenant(), &person],
                )
                .await?
                .get(0);
            let count: i64 = client
                .query_one(
                    &format!(
                        "SELECT count(*) FROM core_agent_chat_messages WHERE {}",
                        matching()
                    ),
                    &[&scope.tenant(), &emails, &phones, &person],
                )
                .await?
                .get(0);
            let rows = client
                .query(
                    &format!(
                        "SELECT seq, direction, status, to_char(created_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI') \
                         FROM core_agent_chat_messages WHERE {} ORDER BY seq LIMIT $5",
                        matching()
                    ),
                    &[&scope.tenant(), &emails, &phones, &person, &(MAX_CANDIDATES as i64)],
                )
                .await?;
            let messages = rows.iter().map(|row| Candidate {
                kind: KIND.into(),
                id: row.get::<_, i64>(0).to_string(),
                summary: format!(
                    "AI chat message {} ({}, {}), {} UTC",
                    row.get::<_, i64>(0),
                    row.get::<_, String>(1),
                    row.get::<_, String>(2),
                    row.get::<_, String>(3),
                ),
            });
            let conv_count: i64 = client
                .query_one(
                    &format!(
                        "SELECT count(*) FROM core_agent_chat_conversations WHERE {}",
                        title_matching()
                    ),
                    &[&scope.tenant(), &emails, &phones],
                )
                .await?
                .get(0);
            let conv_rows = client
                .query(
                    &format!(
                        "SELECT seq, to_char(created_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI') \
                         FROM core_agent_chat_conversations WHERE {} ORDER BY seq LIMIT $4",
                        title_matching()
                    ),
                    &[&scope.tenant(), &emails, &phones, &(MAX_CANDIDATES as i64)],
                )
                .await?;
            let conversations = conv_rows.iter().map(|row| Candidate {
                kind: CONVERSATION_KIND.into(),
                id: row.get::<_, i64>(0).to_string(),
                summary: format!(
                    "AI chat conversation {}, {} UTC",
                    row.get::<_, i64>(0),
                    row.get::<_, String>(1),
                ),
            });
            let saved = client
                .query(
                    "SELECT id,count(*) OVER() FROM core_agent_standing_requests WHERE tenant_id=$1 AND
                 (request_text ILIKE ANY($2) OR regexp_replace(request_text,'[^0-9]','','g') LIKE ANY($3))
                 ORDER BY id LIMIT $4",
                    &[&scope.tenant(), &emails, &phones, &(MAX_CANDIDATES as i64)],
                )
                .await?;
            let request_count: i64 = saved.first().map_or(0, |r| r.get(1));
            let requests = saved.iter().map(|row| {
                let id = row.get::<_, i64>(0).to_string();
                Candidate {
                    kind: REQUEST_KIND.into(),
                    summary: format!("Saved AI request {id}"),
                    id,
                }
            });
            let mut ranked: Vec<(usize, Candidate)> = messages
                .enumerate()
                .chain(conversations.enumerate())
                .chain(requests.enumerate())
                .collect();
            ranked.sort_by_key(|(rank, _)| *rank);
            let candidates: Vec<Candidate> = ranked
                .into_iter()
                .take(MAX_CANDIDATES)
                .map(|(_, candidate)| candidate)
                .collect();
            let truncated = count + conv_count + request_count > candidates.len() as i64;
            Ok(Located {
                kinds: vec![
                    KindCount {
                        kind: REQUEST_KIND.into(),
                        by_person: 0,
                        by_identifier: request_count,
                    },
                    KindCount {
                        kind: KIND.into(),
                        by_person: linked,
                        by_identifier: count,
                    },
                    KindCount {
                        kind: CONVERSATION_KIND.into(),
                        by_person: 0,
                        by_identifier: conv_count,
                    },
                ],
                candidates,
                truncated,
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
            let ids = message_ids(client, scope, subject, LIVE).await?;
            let conv_ids = subject.confirmed_ids(CONVERSATION_KIND);
            let request_ids = subject.confirmed_ids(REQUEST_KIND);
            if ids.is_empty() && conv_ids.is_empty() && request_ids.is_empty() {
                return Ok(Exported::default());
            }
            let messages = exported_messages(client, scope.tenant(), &ids).await?;
            let conv_rows = if conv_ids.is_empty() {
                Vec::new()
            } else {
                client
                    .query(
                        "SELECT seq, id, title, created_at::text \
                         FROM core_agent_chat_conversations \
                         WHERE tenant_id=$1 AND seq=ANY($2) \
                         ORDER BY seq",
                        &[&scope.tenant(), &conv_ids],
                    )
                    .await?
            };
            let conversations: Vec<Value> = conv_rows
                .iter()
                .map(|row| {
                    json!({
                        "seq": row.get::<_, i64>(0),
                        "conversation_id": row.get::<_, String>(1),
                        "title": row.get::<_, String>(2),
                        "created_at": row.get::<_, String>(3),
                    })
                })
                .collect();
            let mut records = serde_json::Map::new();
            if !request_ids.is_empty() {
                let saved = client
                    .query("SELECT id,request_text,frequency,timezone,paused FROM core_agent_standing_requests
                    WHERE tenant_id=$1 AND id=ANY($2) ORDER BY id", &[&scope.tenant(), &request_ids])
                    .await?;
                let requests=saved.iter().map(|r|json!({"id":r.get::<_,i64>(0),"text":r.get::<_,String>(1),
                    "frequency":r.get::<_,String>(2),"timezone":r.get::<_,String>(3),"paused":r.get::<_,bool>(4)})).collect::<Vec<_>>();
                records.insert("saved_requests".into(), json!(requests));
            }
            if !ids.is_empty() {
                records.insert("ai_chat_messages".into(), json!(messages));
            }
            if !conv_ids.is_empty() {
                records.insert("ai_chat_conversations".into(), json!(conversations));
            }
            Ok(Exported {
                records: Value::Object(records),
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
            let ids = message_ids(tx.sql(), scope, subject, &erasable()).await?;
            let conv_ids = subject.confirmed_ids(CONVERSATION_KIND);
            let request_ids = subject.confirmed_ids(REQUEST_KIND);
            erase_selected(tx, scope, grant, holds, ids, conv_ids, request_ids).await
        })
    }
}

/// Chat about records that are wholly the request's person's, for the module
/// that owns them: it calls these from its own personal-data store, and never
/// for a record that is also someone else's.
impl AgentAccess {
    /// How many messages [`AgentAccess::export_chat_about`] would list, for the
    /// owner's `locate`.
    pub async fn count_chat_about(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        kind: &str,
        ids: &[String],
    ) -> Result<KindCount> {
        let count = client
            .query_one(
                &format!(
                    "SELECT count(*) FROM core_agent_chat_messages WHERE {}",
                    about_records(LIVE)
                ),
                &[&scope.tenant(), &kind, &ids],
            )
            .await?
            .get(0);
        Ok(KindCount {
            kind: KIND.into(),
            by_person: count,
            by_identifier: 0,
        })
    }

    /// Every message about the records, for the owner's `export`.
    pub async fn export_chat_about(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        grant: &Disclosure,
        kind: &str,
        ids: &[String],
    ) -> Result<Vec<Value>> {
        grant.check(scope)?;
        let seqs: Vec<i64> = client
            .query(
                &format!(
                    "SELECT seq FROM core_agent_chat_messages WHERE {}",
                    about_records(LIVE)
                ),
                &[&scope.tenant(), &kind, &ids],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        exported_messages(client, scope.tenant(), &seqs).await
    }

    /// Erases chat about a record the owning module is erasing in this transaction.
    /// Merge the result into the owner's erasure answer for audit and hold reporting.
    /// A held message is listed as kept: an owner whose record does not survive its
    /// erasure keeps the record too, or the cleanup owed after the hold is released
    /// has no record to call this for.
    pub async fn erase_chat_about(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        grant: &Erasure,
        holds: &Holds,
        kind: &str,
        id: &str,
    ) -> Result<Erased> {
        grant.check(scope)?;
        // Lock existing parents before selecting again: a reply already in flight
        // can commit while the first query waits for its parent lock.
        let query = format!(
            "SELECT seq FROM core_agent_chat_messages m WHERE {} ORDER BY seq FOR UPDATE",
            about_records(&erasable())
        );
        let about = [id];
        tx.sql()
            .query(&query, &[&scope.tenant(), &kind, &about.as_slice()])
            .await?;
        let ids = tx
            .sql()
            .query(&query, &[&scope.tenant(), &kind, &about.as_slice()])
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        erase_selected(tx, scope, grant, holds, ids, Vec::new(), Vec::new()).await
    }
}

/// Clears the record link an erased message kept for the title of one of
/// `conversations`, now that the title is replaced.
async fn unlink_title_sources(
    sql: &tokio_postgres::Transaction<'_>,
    tenant: i64,
    conversations: &[i64],
) -> Result<Vec<Change>> {
    Ok(sql
        .query(
            &format!(
                "UPDATE core_agent_chat_messages m SET about_kind=NULL, about_id=NULL \
                 FROM core_agent_chat_conversations c \
                 WHERE c.tenant_id=$1 AND c.seq=ANY($2) AND {TITLE_SOURCE} \
                   AND m.erased_at IS NOT NULL AND m.about_kind IS NOT NULL \
                 RETURNING m.seq"
            ),
            &[&tenant, &conversations],
        )
        .await?
        .iter()
        .map(|row| Change {
            kind: "agent_chat_message".into(),
            id: row.get(0),
            old: json!({"record_link": "kept"}),
            new: json!({"record_link_erased": true}),
        })
        .collect())
}

async fn erase_selected(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    grant: &Erasure,
    holds: &Holds,
    ids: Vec<i64>,
    conv_ids: Vec<i64>,
    request_ids: Vec<i64>,
) -> Result<Erased> {
    let mut erased = Erased::default();
    if ids.is_empty() && conv_ids.is_empty() && request_ids.is_empty() {
        return Ok(erased);
    }
    let tenant = scope.tenant();
    if !request_ids.is_empty() {
        let rows = tx.sql().query("SELECT id FROM core_agent_standing_requests WHERE tenant_id=$1 AND id=ANY($2) ORDER BY id FOR UPDATE", &[&tenant, &request_ids]).await?;
        let held = holds
            .records(tx.sql(), grant, REQUEST_KIND, &request_ids)
            .await?;
        let mut remove = Vec::new();
        for row in rows {
            let id: i64 = row.get(0);
            if let Some(hold) = held.get(&id) {
                erased.kept.push(Kept::held(REQUEST_KIND, id, *hold));
            } else {
                remove.push(id);
            }
        }
        if !remove.is_empty() {
            let count = remove.len() as i64;
            tx.mutate(move |sql| {
                        Box::pin(async move {
                            sql.execute("DELETE FROM core_agent_standing_requests WHERE tenant_id=$1 AND id=ANY($2)", &[&tenant, &remove]).await?;
                            Ok((
                                (),
                                remove
                                    .into_iter()
                                    .map(|id| Change {
                                        kind: "agent_standing_request".into(),
                                        id,
                                        old: json!({"saved":true}),
                                        new: Value::Null,
                                    })
                                    .collect(),
                            ))
                        })
                    })
                    .await?;
            erased.count(REQUEST_KIND, Action::Deleted, count);
        }
    }
    if !ids.is_empty() {
        let rows = tx
            .sql()
            .query(
                "SELECT seq, erased_at IS NULL FROM core_agent_chat_messages \
                         WHERE tenant_id=$1 AND seq=ANY($2) \
                         ORDER BY seq FOR UPDATE",
                &[&tenant, &ids],
            )
            .await?;
        let seqs: Vec<i64> = rows.iter().map(|row| row.get(0)).collect();
        let held = holds.records(tx.sql(), grant, KIND, &seqs).await?;
        let mut unheld = Vec::new();
        let mut erase = Vec::new();
        for row in &rows {
            let seq: i64 = row.get(0);
            match held.get(&seq) {
                Some(hold) => erased.kept.push(Kept::held(KIND, seq, *hold)),
                None => {
                    unheld.push(seq);
                    if row.get(1) {
                        erase.push(seq);
                    }
                }
            }
        }
        let titled: Vec<i64> = tx
            .sql()
            .query(
                &format!(
                    "SELECT c.seq FROM core_agent_chat_conversations c \
                             JOIN core_agent_chat_messages m ON {TITLE_SOURCE} \
                             WHERE c.tenant_id=$1 AND c.title_derived AND m.seq=ANY($2) \
                             ORDER BY c.seq"
                ),
                &[&tenant, &unheld],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .filter(|seq| !conv_ids.contains(seq))
            .collect();
        let held_titles = holds
            .records(tx.sql(), grant, CONVERSATION_KIND, &titled)
            .await?;
        let held_seqs: Vec<i64> = held_titles.keys().copied().collect();
        let mut retitle = Vec::new();
        for seq in titled {
            match held_titles.get(&seq) {
                Some(hold) => erased.kept.push(Kept::held(CONVERSATION_KIND, seq, *hold)),
                None => retitle.push(seq),
            }
        }
        let count = erase.len() as i64;
        let retitled_count = retitle.len() as i64;
        if !erase.is_empty() || !retitle.is_empty() {
            tx.mutate(move |sql| {
                Box::pin(async move {
                    let held_source = format!(
                        "EXISTS (SELECT 1 FROM core_agent_chat_conversations c WHERE c.seq=ANY($4) AND {TITLE_SOURCE})"
                    );
                    let rows = sql
                        .query(
                            &format!("UPDATE core_agent_chat_messages m \
                             SET body=$3, \
                                 page_context=NULL, \
                                 about_kind=CASE WHEN {held_source} THEN about_kind END, \
                                 about_id=CASE WHEN {held_source} THEN about_id END, \
                                 status=CASE WHEN status='queued' THEN 'not_delivered' ELSE status END, \
                                 failure_reason=CASE WHEN status='queued' THEN 'Erased by privacy request.' ELSE failure_reason END, \
                                 ended_at=CASE WHEN status='queued' THEN clock_timestamp() ELSE ended_at END, \
                                 erased_at=clock_timestamp() \
                             WHERE tenant_id=$1 AND seq=ANY($2) RETURNING seq"),
                            &[&tenant, &erase, &ERASED, &held_seqs],
                        )
                        .await?;
                    let mut changes: Vec<Change> = rows
                        .iter()
                        .map(|row| Change {
                            kind: "agent_chat_message".into(),
                            id: row.get(0),
                            old: json!({"chat_message": "kept"}),
                            new: json!({"erased": true}),
                        })
                        .collect();
                    let retitled = sql
                        .query(
                            "UPDATE core_agent_chat_conversations c \
                             SET title=( \
                                     SELECT left(COALESCE(a.display_label, a.agent_id), 180) \
                                     FROM core_agent_chat_messages m \
                                     JOIN core_agent_connections a ON a.id=m.connection_id \
                                     WHERE m.tenant_id=c.tenant_id AND m.conversation_id=c.id \
                                     ORDER BY m.seq LIMIT 1 \
                                 ) || ', ' || to_char(c.created_at AT TIME ZONE 'UTC','YYYY-MM-DD'), \
                                 title_derived=false \
                             WHERE c.tenant_id=$1 AND c.seq=ANY($2) \
                             RETURNING c.seq",
                            &[&tenant, &retitle],
                        )
                        .await?;
                    changes.extend(retitled.iter().map(|row| Change {
                        kind: "agent_chat_conversation".into(),
                        id: row.get(0),
                        old: json!({"title": "kept"}),
                        new: json!({"title_erased": true}),
                    }));
                    changes.extend(unlink_title_sources(sql, tenant, &retitle).await?);
                    Ok(((), changes))
                })
            })
            .await?;
        }
        erased.count(KIND, Action::Anonymised, count);
        erased.count(CONVERSATION_KIND, Action::Anonymised, retitled_count);
    }
    if !conv_ids.is_empty() {
        let rows: Vec<i64> = tx
            .sql()
            .query(
                "SELECT seq FROM core_agent_chat_conversations \
                         WHERE tenant_id=$1 AND seq=ANY($2) \
                         ORDER BY seq FOR UPDATE",
                &[&tenant, &conv_ids],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        let held = holds
            .records(tx.sql(), grant, CONVERSATION_KIND, &rows)
            .await?;
        let mut erase = Vec::new();
        for seq in rows {
            match held.get(&seq) {
                Some(hold) => erased.kept.push(Kept::held(CONVERSATION_KIND, seq, *hold)),
                None => erase.push(seq),
            }
        }
        if !erase.is_empty() {
            let count = erase.len() as i64;
            tx.mutate(move |sql| {
                Box::pin(async move {
                    let rows = sql
                        .query(
                            "UPDATE core_agent_chat_conversations \
                                     SET title=$3, title_derived=false \
                                     WHERE tenant_id=$1 AND seq=ANY($2) \
                                     RETURNING seq",
                            &[&tenant, &erase, &ERASED],
                        )
                        .await?;
                    let mut changes: Vec<Change> = rows
                        .iter()
                        .map(|row| Change {
                            kind: "agent_chat_conversation".into(),
                            id: row.get(0),
                            old: json!({"conversation": "kept"}),
                            new: json!({"erased": true}),
                        })
                        .collect();
                    changes.extend(unlink_title_sources(sql, tenant, &erase).await?);
                    Ok(((), changes))
                })
            })
            .await?;
            erased.count(CONVERSATION_KIND, Action::Anonymised, count);
        }
    }
    Ok(erased)
}

inventory::submit! { Contribution::new(PERSONAL_DATA, "core/agent.chat", provenance!(), &PersonalData {
    label: "AI chat about the person",
    kinds: &[KIND, CONVERSATION_KIND, REQUEST_KIND],
    person_subjects: &[],
    handler: &CHAT_STORE,
}) }
inventory::submit! { Contribution::new(RECORD_KINDS, KIND, provenance!(), &RecordKind {
    kind: KIND,
    fields: &[],
    subject_identifier: false,
    person: false,
}) }
inventory::submit! { Contribution::new(RECORD_KINDS, CONVERSATION_KIND, provenance!(), &RecordKind {
    kind: CONVERSATION_KIND,
    fields: &[],
    subject_identifier: false,
    person: false,
}) }

inventory::submit! { Contribution::new(RECORD_KINDS, REQUEST_KIND, provenance!(), &RecordKind {
    kind: REQUEST_KIND, fields: &[], subject_identifier: false, person: false,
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
inventory::submit! { Contribution::new(bilibi_schedule::DECISIONS, "core/agent.chat_retention", provenance!(), &bilibi_schedule::Decision {
    deletes: "AI chat messages", periods: &[crate::chat::CHAT_RETENTION_DAYS],
}) }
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
    /// Deletes unheld chat messages in `scope.tenant()` older than the
    /// tenant's `agent_chat.retention_days` setting (default 90 days) in
    /// bounded batches under the personal-data hold guard, recording a
    /// metadata-only `Change` per deleted message. A derived title expires once
    /// its source message is gone and no hold names the conversation. Also
    /// deletes unheld empty conversations older than the retention period.
    pub async fn prune_chat_messages(&self, db: &mut Db, scope: &Scope) -> Result<u64> {
        let tenant = scope.tenant();
        let client = db.get_mut().await?;
        let days = self
            .settings
            .get_tenant(&**client, tenant, CHAT_RETENTION_DAYS)
            .await?
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(90)
            .clamp(1, 3650);
        let mut deleted = 0u64;
        let mut after: i64 = 0;
        for _ in 0..BATCHES {
            let rows = client
                .query(
                    "SELECT seq FROM core_agent_chat_messages \
                     WHERE tenant_id=$1 AND seq > $2 \
                       AND created_at < now() - make_interval(days => $3) \
                     ORDER BY seq ASC LIMIT $4",
                    &[&tenant, &after, &days, &BATCH],
                )
                .await?;
            if rows.is_empty() {
                break;
            }
            let done = (rows.len() as i64) < BATCH;
            let mut seqs = Vec::with_capacity(rows.len());
            for row in &rows {
                let seq: i64 = row.get(0);
                after = seq;
                seqs.push(seq);
            }
            let (holds, mut hold_guard) =
                bilibi_personal_data::RecordHolds::acquire(client, tenant).await?;
            let held = holds.records(hold_guard.client(), KIND, &seqs).await?;
            let unheld: Vec<i64> = seqs
                .into_iter()
                .filter(|seq| !held.contains_key(seq))
                .collect();
            if !unheld.is_empty() {
                let mut tx = self
                    .mutations
                    .begin(
                        hold_guard.client(),
                        Context::system(
                            tenant,
                            bilibi_schedule::PRINCIPAL,
                            "agent_chat.retention.prune",
                        ),
                    )
                    .await?;
                let batch_deleted = tx
                    .mutate(move |sql| {
                        Box::pin(async move {
                            let removed = sql
                                .query(
                                    "DELETE FROM core_agent_chat_messages \
                                     WHERE tenant_id=$1 AND seq=ANY($2) \
                                     RETURNING seq",
                                    &[&tenant, &unheld],
                                )
                                .await?;
                            let changes: Vec<Change> = removed
                                .iter()
                                .map(|row| Change {
                                    kind: "agent_chat_message".into(),
                                    id: row.get(0),
                                    old: json!({"chat_message": "kept"}),
                                    new: json!({"expired": true}),
                                })
                                .collect();
                            let count = changes.len() as u64;
                            Ok((count, changes))
                        })
                    })
                    .await?;
                tx.commit().await?;
                deleted += batch_deleted;
            }
            hold_guard.release().await?;
            if done {
                break;
            }
        }
        let (holds, mut hold_guard) =
            bilibi_personal_data::RecordHolds::acquire(client, tenant).await?;
        let mut tx = self
            .mutations
            .begin(
                hold_guard.client(),
                Context::system(
                    tenant,
                    bilibi_schedule::PRINCIPAL,
                    "agent_chat.retention.prune_conversations",
                ),
            )
            .await?;
        let empty: Vec<i64> = tx
            .sql()
            .query(
                "SELECT c.seq FROM core_agent_chat_conversations c \
                 WHERE c.tenant_id=$1 \
                   AND c.updated_at < now() - make_interval(days => $2) \
                   AND NOT EXISTS ( \
                       SELECT 1 FROM core_agent_chat_messages m \
                       WHERE m.conversation_id=c.id AND m.tenant_id=c.tenant_id \
                   ) \
                 FOR UPDATE",
                &[&tenant, &days],
            )
            .await?
            .into_iter()
            .map(|row| row.get(0))
            .collect();
        let orphaned: Vec<i64> = tx
            .sql()
            .query(
                &format!(
                    "SELECT c.seq FROM core_agent_chat_conversations c \
                     WHERE c.tenant_id=$1 AND c.title_derived \
                       AND NOT EXISTS (SELECT 1 FROM core_agent_chat_messages m WHERE {TITLE_SOURCE}) \
                     FOR UPDATE"
                ),
                &[&tenant],
            )
            .await?
            .into_iter()
            .map(|row| row.get(0))
            .collect();
        let candidates: Vec<i64> = empty.iter().chain(&orphaned).copied().collect();
        let held = holds
            .records(tx.sql(), CONVERSATION_KIND, &candidates)
            .await?;
        let unheld = |seqs: Vec<i64>| -> Vec<i64> {
            seqs.into_iter()
                .filter(|seq| !held.contains_key(seq))
                .collect()
        };
        let empty_seqs = unheld(empty);
        let expired_titles = unheld(orphaned);
        if !empty_seqs.is_empty() || !expired_titles.is_empty() {
            tx.mutate(move |sql| {
                Box::pin(async move {
                    let removed = sql
                        .query(
                            "DELETE FROM core_agent_chat_conversations \
                             WHERE tenant_id=$1 AND seq=ANY($2) \
                             RETURNING seq, id",
                            &[&tenant, &empty_seqs],
                        )
                        .await?;
                    let mut changes: Vec<Change> = removed
                        .iter()
                        .map(|row| Change {
                            kind: "agent_chat_conversation".into(),
                            id: row.get(0),
                            old: json!({"conversation_id": row.get::<_, String>(1)}),
                            new: json!({"expired": true}),
                        })
                        .collect();
                    let retitled = sql
                        .query(
                            "UPDATE core_agent_chat_conversations SET title=$3, title_derived=false \
                             WHERE tenant_id=$1 AND seq=ANY($2) \
                             RETURNING seq",
                            &[&tenant, &expired_titles, &EXPIRED_TITLE],
                        )
                        .await?;
                    changes.extend(retitled.iter().map(|row| Change {
                        kind: "agent_chat_conversation".into(),
                        id: row.get(0),
                        old: json!({"title": "kept"}),
                        new: json!({"title_expired": true}),
                    }));
                    Ok(((), changes))
                })
            })
            .await?;
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        hold_guard.release().await?;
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
