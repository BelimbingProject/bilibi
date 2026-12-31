//! Address's personal-data store (ADR 05, `base/personal_data`): addresses attached
//! to the person, or to a contact merged into them. Erasure clears the lines,
//! phone, label, postcode, locality and raw input of an address only this
//! person uses, keeping its country so the record still says where in the world
//! it was; an address another party also uses (a company's office) is kept and
//! reported. The person's attachments stay as links to the anonymised address.
//! AI chat about an address only this person uses, and no other person has
//! used, is counted, exported and erased with it.
use bilibi_agent::{AgentAccess, CHAT_CONVERSATION_KIND, CHAT_MESSAGE_KIND};
use bilibi_database::{Change, Db, Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_personal_data::{
    Action, Disclosure, Erased, ErasedRecord, Erasure, Exported, Handler, HandlerFuture, Holds,
    Kept, KeptReason, KindCount, Located, PersonalData, Progress, RecordKind, Subject, ERASED,
    PERSONAL_DATA, RECORD_KINDS,
};
use bilibi_records::Records;
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};
use tokio_postgres::{Client, GenericClient};

const KIND: &str = "address";
struct Bound {
    bulk: Arc<bilibi_bulk_data::BulkData>,
    agent: Arc<AgentAccess>,
}
static BOUND: OnceLock<Bound> = OnceLock::new();

pub(crate) fn bind(
    bulk: Arc<bilibi_bulk_data::BulkData>,
    agent: Arc<AgentAccess>,
) -> bilibi_module_registry::Result<()> {
    BOUND.set(Bound { bulk, agent }).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate Address privacy binding".into())
    })
}
fn bound() -> bilibi_database::Result<&'static Bound> {
    BOUND.get().ok_or(Error::Internal)
}
/// The IDs of the person `$2` and of the contacts merged into them.
fn person_ids() -> String {
    let survivors = Records::survivors_sql();
    format!(
        "ARRAY(SELECT $2::bigint UNION ALL SELECT r.from_id::bigint FROM ({survivors}) r \
         WHERE r.tenant_id=$1 AND r.kind='person' AND r.to_id=$2::bigint::text)"
    )
}
/// Whether another party (a company or another person) also uses address `a`.
fn shared() -> String {
    format!(
        "EXISTS (SELECT 1 FROM address_attachments o WHERE o.tenant_id=a.tenant_id AND o.address_id=a.id \
         AND (o.organisation_id IS NOT NULL OR o.person_id<>ALL({})))",
        person_ids()
    )
}
/// The IDs of the person's addresses, detached ones too.
fn linked() -> String {
    format!(
        "SELECT s.address_id FROM address_person_subjects s WHERE s.tenant_id=$1 AND s.person_id=ANY({})",
        person_ids()
    )
}
/// The person's addresses no other party uses and no other person has used: AI
/// chat about them is the person's too.
async fn only_theirs(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    person: i64,
) -> bilibi_database::Result<Vec<String>> {
    let (linked, shared, people) = (linked(), shared(), person_ids());
    Ok(client
        .query(
            &format!(
                "SELECT a.id::text FROM addresses a WHERE a.tenant_id=$1 AND a.id IN ({linked}) AND NOT {shared} AND NOT EXISTS \
                 (SELECT 1 FROM address_person_subjects x WHERE x.tenant_id=a.tenant_id AND x.address_id=a.id AND x.person_id<>ALL({people})) \
                 ORDER BY a.id"
            ),
            &[&tenant, &person],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}
const FIELDS: [&str; 9] = [
    "label",
    "phone",
    "line1",
    "line2",
    "line3",
    "locality",
    "postcode",
    "raw_input",
    "source_ref",
];

struct Addresses;
static ADDRESSES: Addresses = Addresses;
impl Handler for Addresses {
    fn locate<'a>(
        &'a self,
        client: &'a tokio_postgres::Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
    ) -> HandlerFuture<'a, Located> {
        Box::pin(async move {
            let client = client.client();
            let count: i64 = client
                .query_one(
                    &format!(
                        "SELECT count(*) FROM addresses WHERE tenant_id=$1 AND id IN ({})",
                        linked()
                    ),
                    &[&scope.tenant(), &subject.person.get()],
                )
                .await?
                .get(0);
            let own = only_theirs(client, scope.tenant(), subject.person.get()).await?;
            let chat = bound()?
                .agent
                .count_chat_about(client, scope, KIND, &own)
                .await?;
            Ok(Located {
                kinds: vec![
                    KindCount {
                        kind: KIND.into(),
                        by_person: count,
                        by_identifier: 0,
                    },
                    chat,
                ],
                ..Located::default()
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
            let rows = client
                .query(
                    &format!("SELECT a.id,a.label,a.phone,a.line1,a.line2,a.line3,a.locality,a.postcode,a.country_iso,t.kinds,t.is_primary,a.admin1_code,a.raw_input,a.source_ref \
                     FROM addresses a LEFT JOIN address_attachments t ON t.tenant_id=a.tenant_id AND t.address_id=a.id AND t.person_id=ANY({}) \
                     WHERE a.tenant_id=$1 AND a.id IN ({}) ORDER BY a.id,t.id", person_ids(), linked()),
                    &[&scope.tenant(), &subject.person.get()],
                )
                .await?;
            let records: Vec<Value> = rows
                .iter()
                .map(|row| {
                    json!({
                        "id": row.get::<_, i64>(0), "label": row.get::<_, Option<String>>(1), "phone": row.get::<_, Option<String>>(2),
                        "line1": row.get::<_, Option<String>>(3), "line2": row.get::<_, Option<String>>(4), "line3": row.get::<_, Option<String>>(5),
                        "locality": row.get::<_, Option<String>>(6), "postcode": row.get::<_, Option<String>>(7),
                        "country": row.get::<_, Option<String>>(8), "kinds": row.get::<_, Option<Vec<String>>>(9), "primary": row.get::<_, Option<bool>>(10),
                        // Every field erasure clears is also disclosed.
                        "admin1": row.get::<_, Option<String>>(11), "raw_input": row.get::<_, Option<String>>(12),
                        "source_ref": row.get::<_, Option<String>>(13),
                    })
                })
                .collect();
            let own = only_theirs(client, scope.tenant(), subject.person.get()).await?;
            let chat = bound()?
                .agent
                .export_chat_about(client, scope, grant, KIND, &own)
                .await?;
            Ok(Exported {
                records: json!({"addresses": records, "ai_chat_messages": chat}),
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
            bilibi_person::lock_erasure_subject(tx, scope, grant).await?;
            let tenant = scope.tenant();
            let (linked, shared) = (linked(), shared());
            // Take address locks before reading sharing: an attach waiting on
            // the same lock must not be missed by an older statement snapshot.
            tx.sql().query(
                &format!("SELECT id FROM addresses WHERE tenant_id=$1 AND id IN ({linked}) ORDER BY id FOR UPDATE"),
                &[&tenant, &subject.person.get()],
            ).await?;
            let rows = tx
                .sql()
                .query(
                    &format!("SELECT a.id,a.label,a.phone,a.line1,a.line2,a.line3,a.locality,a.postcode,a.raw_input,a.source_ref,\
                     {shared} AS shared \
                     FROM addresses a WHERE a.tenant_id=$1 AND a.id IN ({linked}) ORDER BY a.id FOR UPDATE OF a"),
                    &[&tenant, &subject.person.get()],
                )
                .await?;
            let own = only_theirs(tx.sql(), tenant, subject.person.get()).await?;
            let mut erased = Erased::default();
            let mut count = 0;
            let ids: Vec<i64> = rows.iter().map(|row| row.get(0)).collect();
            let mut held = holds.records(tx.sql(), grant, KIND, &ids).await?;
            // A hold placed on a contact before it was merged keeps what is
            // filed under that contact.
            let filed: Vec<(i64, i64)> = tx
                .sql()
                .query(
                    &format!("SELECT s.address_id,s.person_id FROM address_person_subjects s WHERE s.tenant_id=$1 AND s.person_id=ANY({})", person_ids()),
                    &[&tenant, &subject.person.get()],
                )
                .await?
                .iter()
                .map(|row| (row.get(0), row.get(1)))
                .collect();
            let people: Vec<i64> = filed.iter().map(|(_, person)| *person).collect();
            let people = holds.persons(tx.sql(), grant, &people).await?;
            for (address, person) in filed {
                if let Some(hold) = people.get(&person) {
                    held.entry(address).or_insert(*hold);
                }
            }
            if rows.iter().any(|row| {
                !held.contains_key(&row.get::<_, i64>(0)) && !row.get::<_, bool>("shared")
            }) {
                let bulk = &bound()?.bulk;
                for record_type in bulk.import_keys_for_table("addresses") {
                    bulk.erase_exports_in(tx, scope, grant, record_type).await?;
                }
            }
            for row in rows {
                let id: i64 = row.get(0);
                if let Some(hold) = held.get(&id) {
                    erased.kept.push(Kept::held(KIND, id, *hold));
                    continue;
                }
                if row.get::<_, bool>("shared") {
                    erased.kept.push(Kept {
                        kind: KIND.into(),
                        id: id.to_string(),
                        reason: KeptReason::Shared,
                        until: None,
                        hold: None,
                    });
                    continue;
                }
                // The address row stays, so the cleanup owed for a held message
                // calls this again.
                if own.contains(&id.to_string()) {
                    erased.merge(
                        bound()?
                            .agent
                            .erase_chat_about(tx, scope, grant, holds, KIND, &id.to_string())
                            .await?,
                    );
                }
                let mut before = serde_json::Map::new();
                for (index, field) in FIELDS.iter().enumerate() {
                    before.insert(
                        (*field).into(),
                        json!(row.get::<_, Option<String>>(index + 1)),
                    );
                }
                // An empty address is still written while its history holds
                // values, since the database clears evidence only of a record
                // this transaction changed; otherwise it is not a write.
                let live = before.values().any(|v| !v.is_null());
                if !live && !bilibi_audit::holds_values(tx, KIND, id).await? {
                    count += 1;
                    continue;
                }
                let before = Value::Object(before);
                tx.mutate(move |sql| {
                    Box::pin(async move {
                        sql.execute(
                            "UPDATE addresses SET label=NULL,phone=NULL,line1=NULL,line2=NULL,line3=NULL,locality=NULL,postcode=NULL,\
                             raw_input=NULL,source_ref=NULL,verification_status='unverified',version=version+1,updated_at=now() \
                             WHERE tenant_id=$1 AND id=$2",
                            &[&tenant, &id],
                        )
                        .await?;
                        // `[erased]` where a value was, so the trail tells erasure from absence.
                        let after = Value::Object(before.as_object().into_iter().flatten().map(|(f, v)| (f.clone(), if v.is_null() { Value::Null } else { json!(ERASED) })).collect());
                        Ok(((), vec![Change { kind: KIND.into(), id, old: before, new: after }]))
                    })
                })
                .await?;
                erased.records.push(ErasedRecord {
                    kind: KIND.into(),
                    id,
                    person: None,
                });
                count += 1;
            }
            erased.count(KIND, Action::Anonymised, count);
            Ok(erased)
        })
    }

    fn after_erase<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        subject: &'a Subject,
        grant: &'a Erasure,
        _holds: &'a Holds,
        progress: &'a dyn Progress,
    ) -> HandlerFuture<'a, ()> {
        Box::pin(async move {
            grant.check_subject(scope, subject)?;
            let bulk = &bound()?.bulk;
            for record_type in bulk.import_keys_for_table("addresses") {
                bulk.remove_erased_exports(db, scope, grant, record_type, progress)
                    .await?;
            }
            Ok(())
        })
    }
}

inventory::submit! { Contribution::new(PERSONAL_DATA, "core/address.addresses",
Provenance { module: "core/address", source: file!(), line: line!() },
&PersonalData { label: "Addresses and AI chat about them", kinds: &[KIND, CHAT_MESSAGE_KIND, CHAT_CONVERSATION_KIND], person_subjects: &[], handler: &ADDRESSES }) }
inventory::submit! { Contribution::new(RECORD_KINDS, "core/address.address",
Provenance { module: "core/address", source: file!(), line: line!() },
&RecordKind { kind: KIND, fields: &FIELDS, subject_identifier: false, person: false }) }
