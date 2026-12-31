//! The row rewrites an erasure makes in its own transaction: removing the
//! person's links from a shared document, and anonymising every other one.
use super::{to_person, REVISION_FIELDS};
use crate::{FILE_RECORD, LINK_RECORD, RECORD, REVISION_RECORD};
use bilibi_database::{Change, MutationTransaction, Result};
use bilibi_personal_data::{ErasedRecord, ERASED};
use serde_json::{json, Value};

/// What an erased link reads: the column must stay an https URL until the
/// erasure removes the row, and `.invalid` never resolves.
const ERASED_URL: &str = "https://erased.invalid/";

/// Removes the links to the person (`people`, their contact records) from a document another record shares.
pub(super) async fn unlink(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    document: i64,
    people: Vec<String>,
) -> Result<()> {
    tx.mutate(move |sql| Box::pin(async move {
        let changes = sql.query(
            &format!("DELETE FROM core_document_links l WHERE l.tenant_id=$1 AND l.document_id=$2 AND {} RETURNING l.id,l.record_kind,l.record_id", to_person(3)),
            &[&tenant, &document, &people],
        ).await?.iter().map(|row| Change {
            kind: LINK_RECORD.into(), id: row.get(0),
            old: json!({"document_id":document,"record":{"kind":row.get::<_,String>(1),"id":row.get::<_,String>(2)}}),
            new: json!({}),
        }).collect();
        Ok(((), changes))
    })).await
}

/// Replaces every personal value of the document, its revisions and their
/// ledger rows, and marks it as erased (deleting, finished by
/// `after_erase`, never by the delete job), in the erasing transaction. The
/// changes record `[erased]` where a value was.
pub(super) async fn anonymise(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
    document: i64,
) -> Result<Vec<ErasedRecord>> {
    tx.mutate(move |sql| Box::pin(async move {
        let mut changes = Vec::new();
        let erased = |value: Option<String>| value.map(|_| json!(ERASED)).unwrap_or(Value::Null);
        for row in sql.query(
            "SELECT id,file_name FROM core_document_files WHERE tenant_id=$1 AND id IN (SELECT file_id FROM core_document_revisions WHERE tenant_id=$1 AND document_id=$2 AND file_id IS NOT NULL) ORDER BY id FOR UPDATE",
            &[&tenant, &document],
        ).await? {
            let (id, file_name): (i64, String) = (row.get(0), row.get(1));
            sql.execute("UPDATE core_document_files SET file_name=$3 WHERE tenant_id=$1 AND id=$2", &[&tenant, &id, &ERASED]).await?;
            changes.push(Change { kind: FILE_RECORD.into(), id, old: json!({"file_name": file_name}), new: json!({"file_name": ERASED}) });
        }
        for row in sql.query(
            "SELECT id,name,file_name,external_url,change_log,label FROM core_document_revisions WHERE tenant_id=$1 AND document_id=$2 ORDER BY id FOR UPDATE",
            &[&tenant, &document],
        ).await? {
            let id: i64 = row.get(0);
            let old: Vec<Option<String>> = (1..6).map(|i| row.get(i)).collect();
            sql.execute(
                "UPDATE core_document_revisions SET name=$3,file_name=CASE WHEN file_name IS NULL THEN NULL ELSE $3 END,external_url=CASE WHEN external_url IS NULL THEN NULL ELSE $4 END,change_log=$3,label=NULL WHERE tenant_id=$1 AND id=$2",
                &[&tenant, &id, &ERASED, &ERASED_URL],
            ).await?;
            let old_values = json!(REVISION_FIELDS.iter().zip(&old).map(|(f, v)| ((*f).to_owned(), json!(v))).collect::<serde_json::Map<_, _>>());
            let new_values = json!(REVISION_FIELDS.iter().zip(old).map(|(f, v)| ((*f).to_owned(), erased(v))).collect::<serde_json::Map<_, _>>());
            changes.push(Change { kind: REVISION_RECORD.into(), id, old: old_values, new: new_values });
        }
        let row = sql.query_one(
            "SELECT name,external_url,custom_fields,deleting_at IS NOT NULL FROM core_documents WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &document],
        ).await?;
        let (name, url, custom, deleting): (String, Option<String>, Value, bool) = (row.get(0), row.get(1), row.get(2), row.get(3));
        sql.execute(
            "UPDATE core_documents SET name=$3,external_url=CASE WHEN external_url IS NULL THEN NULL ELSE $4 END,custom_fields='{}'::jsonb,deleting_at=coalesce(deleting_at,now()),erased_at=now(),version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2",
            &[&tenant, &document, &ERASED, &ERASED_URL],
        ).await?;
        let custom_erased = if custom.as_object().is_some_and(|o| !o.is_empty()) { json!(ERASED) } else { json!({}) };
        changes.push(Change {
            kind: RECORD.into(), id: document,
            old: json!({"name": name, "external_url": url, "custom_fields": custom, "deleting": deleting}),
            new: json!({"name": ERASED, "external_url": erased(url.clone()), "custom_fields": custom_erased, "deleting": true}),
        });
        let records = changes
            .iter()
            .filter(|c| c.kind != LINK_RECORD)
            .map(|c| ErasedRecord { kind: c.kind.clone(), id: c.id, person: None })
            .collect();
        Ok((records, changes))
    })).await
}
