//! Base Events published by `core/document` (`base/events`).
use crate::{Link, WriteResult, LINKED, RECORD};
use bilibi_database::MutationTransaction;
use bilibi_events::{Events, NewEvent};
use bilibi_tenancy::Scope;
use serde_json::json;

/// Records `core/document.linked` (v1) in the same transaction that inserted a
/// `core_document_links` row. Payload carries only opaque IDs, the linked
/// record reference, actor ID, reason, and UTC timestamp — never document
/// names, file names, URLs, or free text (privacy erasure rules, #659).
pub(crate) async fn record_linked(
    events: &Events,
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    document_id: i64,
    link: &Link,
    reason: &str,
) -> WriteResult<()> {
    let subject = format!("{RECORD}:{document_id}");
    let key = format!("link:{}", link.id);
    let mut payload = json!({
        "tenant_id": scope.tenant(),
        "document_id": document_id,
        "link_id": link.id,
        "related": {
            "kind": link.record.kind,
            "id": link.record.id,
        },
        "actor_id": scope.user(),
        "reason": reason,
        "occurred_at": link.linked_at.to_string(),
    });
    if let Some(name) = scope.principal() {
        payload["actor_principal"] = json!(name);
    }
    if link.record.kind == "person" {
        payload["person_id"] = json!(link.record.id);
    }
    events
        .record(
            tx,
            NewEvent {
                name: LINKED,
                subject: &subject,
                key: &key,
                payload,
            },
        )
        .await?;
    Ok(())
}
