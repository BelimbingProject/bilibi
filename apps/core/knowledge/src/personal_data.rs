//! Personal-data stores (`base/personal_data`) for `core/knowledge`:
//! 1. `core/knowledge.readers` (`core.knowledge.rating`): locates, exports and
//!    erases a person's staff or portal votes and daily views while keeping
//!    anonymous aggregate counts on revisions.
//! 2. `core/knowledge.gaps` (`core.knowledge.gap`): locates, exports and erases
//!    unanswered-question rows whose `source` points to the person record,
//!    clearing `sample_question` in audit evidence.
use crate::{GAP_RECORD, MODULE, RATING_RECORD};
use bilibi_database::{Change, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_personal_data::{
    Action, Disclosure, Erased, ErasedRecord, Erasure, Exported, Handler, HandlerFuture, Holds,
    Kept, KindCount, Located, PersonalData, RecordKind, Subject, PERSONAL_DATA, RECORD_KINDS,
};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use tokio_postgres::Client;

pub const READERS_STORE: &str = "core/knowledge.readers";
pub const GAPS_STORE: &str = "core/knowledge.gaps";

const PERSON_SOURCE_KINDS: &[&str] = &["person", "core/person", "core.person"];

fn theirs(kind_col: &str, id_col: &str) -> String {
    format!(
        "v.tenant_id=$1 AND ((v.{kind_col}='customer' AND v.{id_col}=$2) OR (v.{kind_col}='user' AND v.{id_col} IN \
         (SELECT u.id FROM users u WHERE u.tenant_id=$1 AND u.person_id=$2)))"
    )
}

macro_rules! provenance {
    () => {
        Provenance {
            module: MODULE,
            source: file!(),
            line: line!(),
        }
    };
}

struct Readers;
static READERS: Readers = Readers;

impl Handler for Readers {
    fn locate<'a>(
        &'a self,
        client: &'a tokio_postgres::Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
    ) -> HandlerFuture<'a, Located> {
        Box::pin(async move {
            let by_person: i64 = client
                .query_one(
                    &format!(
                        "SELECT count(DISTINCT revision_id) FROM (\
                         SELECT v.revision_id FROM core_knowledge_votes v WHERE {} UNION \
                         SELECT v.revision_id FROM core_knowledge_views v WHERE {}) r",
                        theirs("voter_kind", "voter_id"),
                        theirs("viewer_kind", "viewer_id")
                    ),
                    &[&scope.tenant(), &subject.person.get()],
                )
                .await?
                .get(0);
            Ok(Located {
                kinds: vec![KindCount {
                    kind: RATING_RECORD.into(),
                    by_person,
                    by_identifier: 0,
                }],
                candidates: Vec::new(),
                truncated: false,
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
            let person = subject.person.get();
            let params: [&(dyn tokio_postgres::types::ToSql + Sync); 2] =
                [&scope.tenant(), &person];
            let votes: Vec<Value> = client
                .query(
                    &format!(
                        "SELECT jsonb_build_object('article_id',v.article_id,'revision_id',v.revision_id,'useful',v.useful,'voted_at',v.voted_at) \
                         FROM core_knowledge_votes v WHERE {} ORDER BY v.voted_at, v.revision_id",
                        theirs("voter_kind", "voter_id")
                    ),
                    &params,
                )
                .await?
                .iter()
                .map(|r| r.get(0))
                .collect();
            let views: Vec<Value> = client
                .query(
                    &format!(
                        "SELECT jsonb_build_object('article_id',v.article_id,'revision_id',v.revision_id,'day',v.day) \
                         FROM core_knowledge_views v WHERE {} ORDER BY v.day, v.revision_id",
                        theirs("viewer_kind", "viewer_id")
                    ),
                    &params,
                )
                .await?
                .iter()
                .map(|r| r.get(0))
                .collect();
            Ok(Exported {
                records: json!({"article_votes": votes, "article_views": views}),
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
            let (tenant, person) = (scope.tenant(), subject.person.get());
            let mut result = Erased::default();
            let mut found: BTreeMap<i64, (i64, i64)> = BTreeMap::new();
            for (table, kind_col, id_col, is_vote) in [
                ("core_knowledge_votes", "voter_kind", "voter_id", true),
                ("core_knowledge_views", "viewer_kind", "viewer_id", false),
            ] {
                let rows = tx
                    .sql()
                    .query(
                        &format!(
                            "SELECT v.revision_id FROM {table} v WHERE {} ORDER BY v.revision_id FOR UPDATE",
                            theirs(kind_col, id_col)
                        ),
                        &[&tenant, &person],
                    )
                    .await?;
                for row in &rows {
                    let entry = found.entry(row.get(0)).or_default();
                    if is_vote {
                        entry.0 += 1;
                    } else {
                        entry.1 += 1;
                    }
                }
            }
            let ids: Vec<i64> = found.keys().copied().collect();
            let held = holds.records(tx.sql(), grant, RATING_RECORD, &ids).await?;
            let mut due = Vec::new();
            for (revision, counts) in &found {
                match held.get(revision) {
                    Some(hold) => result.kept.push(Kept::held(RATING_RECORD, revision, *hold)),
                    None => due.push((*revision, *counts)),
                }
            }
            if due.is_empty() {
                return Ok(result);
            }
            let erased: Vec<i64> = due.iter().map(|(revision, _)| *revision).collect();
            let revisions = erased.clone();
            tx.mutate(move |sql| {
                Box::pin(async move {
                    for (table, kind_col, id_col) in [
                        ("core_knowledge_votes", "voter_kind", "voter_id"),
                        ("core_knowledge_views", "viewer_kind", "viewer_id"),
                    ] {
                        sql.execute(
                            &format!(
                                "DELETE FROM {table} v WHERE {} AND v.revision_id=ANY($3)",
                                theirs(kind_col, id_col)
                            ),
                            &[&tenant, &person, &revisions],
                        )
                        .await?;
                    }
                    Ok((
                        (),
                        due.into_iter()
                            .map(|(revision, (votes, views))| Change {
                                kind: RATING_RECORD.into(),
                                id: revision,
                                old: json!({"erased": false}),
                                new: json!({"erased": true, "votes": votes, "views": views}),
                            })
                            .collect(),
                    ))
                })
            })
            .await?;
            result.count(
                RATING_RECORD,
                Action::Deleted,
                i64::try_from(erased.len()).unwrap_or(0),
            );
            result.records = erased
                .into_iter()
                .map(|id| ErasedRecord {
                    kind: RATING_RECORD.into(),
                    id,
                    person: Some(person),
                })
                .collect();
            Ok(result)
        })
    }
}

struct GapStore;
static GAPS: GapStore = GapStore;

impl Handler for GapStore {
    fn locate<'a>(
        &'a self,
        client: &'a tokio_postgres::Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
    ) -> HandlerFuture<'a, Located> {
        Box::pin(async move {
            let person_str = subject.person.get().to_string();
            let by_person: i64 = client
                .query_one(
                    "SELECT COUNT(*)::bigint FROM core_knowledge_gaps \
                     WHERE tenant_id=$1 AND source_kind=ANY($2) AND source_id=$3",
                    &[&scope.tenant(), &PERSON_SOURCE_KINDS, &person_str],
                )
                .await?
                .get(0);
            Ok(Located {
                kinds: vec![KindCount {
                    kind: GAP_RECORD.into(),
                    by_person,
                    by_identifier: 0,
                }],
                candidates: Vec::new(),
                truncated: false,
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
            let person_str = subject.person.get().to_string();
            let confirmed = subject.confirmed_ids(GAP_RECORD);
            let rows: Vec<Value> = client
                .query(
                    "SELECT jsonb_build_object(\
                        'id', id, 'audience', audience, 'language', language, \
                        'topic', topic, 'sample_question', sample_question, \
                        'ask_count', ask_count, 'status', status, \
                        'first_asked_at', first_asked_at, 'last_asked_at', last_asked_at\
                     ) FROM core_knowledge_gaps \
                     WHERE tenant_id=$1 \
                       AND ((source_kind=ANY($2) AND source_id=$3) OR id=ANY($4)) \
                     ORDER BY id ASC",
                    &[
                        &scope.tenant(),
                        &PERSON_SOURCE_KINDS,
                        &person_str,
                        &confirmed,
                    ],
                )
                .await?
                .iter()
                .map(|r| r.get(0))
                .collect();
            Ok(Exported {
                records: json!({"unanswered_questions": rows}),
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
            let tenant = scope.tenant();
            let person = subject.person.get();
            let person_str = person.to_string();
            let confirmed = subject.confirmed_ids(GAP_RECORD);
            let locked = tx
                .sql()
                .query(
                    "SELECT id, topic, sample_question, status, version \
                     FROM core_knowledge_gaps \
                     WHERE tenant_id=$1 \
                       AND ((source_kind=ANY($2) AND source_id=$3) OR id=ANY($4)) \
                     ORDER BY id ASC FOR UPDATE",
                    &[&tenant, &PERSON_SOURCE_KINDS, &person_str, &confirmed],
                )
                .await?;
            let mut result = Erased::default();
            if locked.is_empty() {
                return Ok(result);
            }
            let ids: Vec<i64> = locked.iter().map(|r| r.get(0)).collect();
            let held = holds.records(tx.sql(), grant, GAP_RECORD, &ids).await?;
            let mut due = Vec::new();
            for row in locked {
                let id: i64 = row.get(0);
                if let Some(&hold_id) = held.get(&id) {
                    result.kept.push(Kept::held(GAP_RECORD, id, hold_id));
                } else {
                    due.push((
                        id,
                        row.get::<_, String>(1),
                        row.get::<_, String>(2),
                        row.get::<_, String>(3),
                        row.get::<_, i64>(4),
                    ));
                }
            }
            if due.is_empty() {
                return Ok(result);
            }
            let due_ids: Vec<i64> = due.iter().map(|d| d.0).collect();
            let ids_for_delete = due_ids.clone();
            tx.mutate(move |sql| {
                Box::pin(async move {
                    sql.execute(
                        "DELETE FROM core_knowledge_gaps WHERE tenant_id=$1 AND id=ANY($2)",
                        &[&tenant, &ids_for_delete],
                    )
                    .await?;
                    let changes = due
                        .into_iter()
                        .map(|(id, topic, sample, status, ver)| Change {
                            kind: GAP_RECORD.into(),
                            id,
                            old: json!({
                                "topic": topic,
                                "sample_question": sample,
                                "status": status,
                                "version": ver,
                            }),
                            new: json!({}),
                        })
                        .collect();
                    Ok(((), changes))
                })
            })
            .await?;
            result.count(
                GAP_RECORD,
                Action::Deleted,
                i64::try_from(due_ids.len()).unwrap_or(0),
            );
            result.records = due_ids
                .into_iter()
                .map(|id| ErasedRecord {
                    kind: GAP_RECORD.into(),
                    id,
                    person: Some(person),
                })
                .collect();
            Ok(result)
        })
    }
}

inventory::submit! {
    Contribution::new(
        PERSONAL_DATA,
        READERS_STORE,
        provenance!(),
        &PersonalData {
            label: "Knowledge article votes and views",
            kinds: &[RATING_RECORD],
            person_subjects: &[],
            handler: &READERS,
        },
    )
}

inventory::submit! {
    Contribution::new(
        RECORD_KINDS,
        "core/knowledge.rating",
        provenance!(),
        &RecordKind {
            kind: RATING_RECORD,
            fields: &[],
            subject_identifier: false,
            person: false,
        },
    )
}

inventory::submit! {
    Contribution::new(
        PERSONAL_DATA,
        GAPS_STORE,
        provenance!(),
        &PersonalData {
            label: "Unanswered knowledge questions",
            kinds: &[GAP_RECORD],
            person_subjects: &[],
            handler: &GAPS,
        },
    )
}

inventory::submit! {
    Contribution::new(
        RECORD_KINDS,
        "core/knowledge.gap",
        provenance!(),
        &RecordKind {
            kind: GAP_RECORD,
            fields: &["sample_question"],
            subject_identifier: false,
            person: false,
        },
    )
}
