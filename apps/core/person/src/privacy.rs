//! Person's personal-data store (ADR 05, `base/personal_data`): the person's
//! record and those merged into it, with each one's own attachments
//! (`core.person` Media subject) and documents (`core.person` Artifacts
//! owner). Erasure anonymises each record to a stub that keeps its ID, kind
//! and links, so affiliations, accounts and
//! other records still point at it, and marks it erased. Files are read and
//! removed only through the grant-checked paths of Media and Artifacts, so a
//! retired person's documents and those filed under another company are
//! reached too, and nothing else gains that reach. Other people sharing an
//! email or phone are counted for the operator, never touched.
use crate::{
    files::{ARTIFACT_OWNER, ATTACHMENT_SUBJECT, FILES},
    model::{Person, COLUMNS},
};
use bilibi_artifacts::Artifacts;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_media::{AttachmentSubject, Media, ASSET_KIND, ATTACHMENT_KIND};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_party_ids::OrganisationId;
use bilibi_personal_data::{
    Action, Disclosure, Erased, ErasedRecord, Erasure, Exported, File, FileRef, Handler,
    HandlerFuture, Holds, Identifier, Kept, KeptReason, KindCount, Located, PersonalData, Progress,
    RecordKind, Subject, ERASED, PERSONAL_DATA, RECORD_KINDS,
};
use bilibi_tenancy::Scope;
use serde_json::json;
use std::sync::{Arc, OnceLock};
use tokio_postgres::{Client, GenericClient};

/// The audit record kind person changes use.
const PERSON_KIND: &str = "person";
const FIELDS: [&str; 5] = ["name", "code", "email", "phone", "custom"];
/// The kind a kept document is listed under.
const DOCUMENT_KIND: &str = "core.person document";

/// Shares the Person row locks with writes that attach records to the subject,
/// on any of their contact records.
/// On contention, let the erasure job retry without holding other locks.
pub async fn lock_erasure_subject(
    tx: &MutationTransaction<'_>,
    scope: &Scope,
    grant: &Erasure,
) -> Result<()> {
    grant.check(scope)?;
    if tx.context().tenant != scope.tenant() {
        return Err(Error::Forbidden);
    }
    let people = grant.people().ok_or(Error::Forbidden)?;
    tx.sql()
        .query(
            "SELECT id FROM persons WHERE tenant_id=$1 AND id=ANY($2) ORDER BY id FOR UPDATE NOWAIT",
            &[&scope.tenant(), &people.ids()],
        )
        .await
        .map_err(|error| {
            let error = Error::from(error);
            if error.is_retryable_lock_contention() {
                Error::Conflict
            } else {
                error
            }
        })?;
    Ok(())
}

struct Files {
    media: Arc<Media>,
    artifacts: Arc<Artifacts>,
    bulk: Arc<bilibi_bulk_data::BulkData>,
}
static SERVICES: OnceLock<Files> = OnceLock::new();
/// Bound once by the Person service factory.
pub(crate) fn bind(
    media: Arc<Media>,
    artifacts: Arc<Artifacts>,
    bulk: Arc<bilibi_bulk_data::BulkData>,
) -> bilibi_module_registry::Result<()> {
    SERVICES
        .set(Files {
            media,
            artifacts,
            bulk,
        })
        .map_err(|_| {
            bilibi_module_registry::RegistryError::Service(
                "duplicate person privacy binding".into(),
            )
        })
}
fn services() -> Result<&'static Files> {
    SERVICES.get().ok_or(Error::Internal)
}
fn media_error(error: bilibi_media::Error) -> Error {
    match error {
        bilibi_media::Error::Database(error) => error,
        bilibi_media::Error::NotFound => Error::NotFound,
        _ => Error::Internal,
    }
}
fn artifact_error(error: bilibi_artifacts::Error) -> Error {
    match error {
        bilibi_artifacts::Error::Database(error) => error,
        bilibi_artifacts::Error::NotFound => Error::NotFound,
        _ => Error::Internal,
    }
}

fn identifiers(subject: &Subject) -> (Vec<String>, Vec<String>) {
    let (mut emails, mut phones) = (Vec::new(), Vec::new());
    for identifier in &subject.identifiers {
        match identifier {
            Identifier::Email(value) => emails.push(value.to_lowercase()),
            // Digits only, compared with the stored phone's digits, so
            // `+60 12-345 6789` and `60123456789` match.
            Identifier::Phone(value) => {
                let digits: String = value.chars().filter(char::is_ascii_digit).collect();
                if !digits.is_empty() {
                    phones.push(digits);
                }
            }
        }
    }
    (emails, phones)
}
/// The person's contact records, by ID.
async fn contacts(
    client: &impl GenericClient,
    scope: &Scope,
    subject: &Subject,
    lock: bool,
) -> Result<Vec<Person>> {
    let sql = format!(
        "SELECT {COLUMNS} FROM persons WHERE tenant_id=$1 AND id=ANY($2) ORDER BY id{}",
        if lock { " FOR UPDATE" } else { "" }
    );
    client
        .query(&sql, &[&scope.tenant(), &subject.people.ids()])
        .await?
        .iter()
        .map(Person::from_row)
        .collect()
}
/// One contact record's attachments.
fn attachments_of(id: &str) -> AttachmentSubject<'_> {
    AttachmentSubject {
        kind: ATTACHMENT_SUBJECT,
        id,
    }
}

async fn optional_locate<T>(
    tx: &tokio_postgres::Transaction<'_>,
    read: impl std::future::Future<Output = Result<T>>,
) -> Result<Option<T>> {
    tx.batch_execute("SAVEPOINT person_locate_optional").await?;
    let result = read.await;
    if matches!(&result, Err(Error::Database(_))) {
        tx.batch_execute("ROLLBACK TO SAVEPOINT person_locate_optional")
            .await?;
    }
    tx.batch_execute("RELEASE SAVEPOINT person_locate_optional")
        .await?;
    Ok(result.ok())
}

/// Replaces one contact record's personal values with its stub.
async fn anonymise(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    old: Person,
    erased: &mut Erased,
) -> Result<()> {
    let id = old.id.get();
    erased.count(PERSON_KIND, Action::Anonymised, 1);
    // Current values decide, not an earlier erasure's mark: the stub may have
    // been edited since. A clean stub is still written while its history holds
    // values, since the database clears evidence only of a record this
    // transaction changed; otherwise it is not a write.
    let live = old.name != ERASED
        || old.code != format!("erased-{id}")
        || old.email.is_some()
        || old.phone.is_some()
        || !old.custom.is_empty();
    if !live && !bilibi_audit::holds_values(tx, PERSON_KIND, id).await? {
        return Ok(());
    }
    let tenant = scope.tenant();
    let before = old.json();
    tx.mutate(move |sql| {
        Box::pin(async move {
            let row = sql
                .query_one(
                    &format!("UPDATE persons SET name=$3,code='erased-'||id,email=NULL,phone=NULL,custom_fields='{{}}'::jsonb,erased_at=coalesce(erased_at,now()),version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2 RETURNING {COLUMNS}"),
                    &[&tenant, &id, &ERASED],
                )
                .await?;
            // `[erased]` where a value was: erasure, not absence.
            let mut after = Person::from_row(&row)?.json();
            // The code's new value is its `erased-<id>` stub.
            for field in FIELDS.into_iter().filter(|f| *f != "code") {
                let held = match &before[field] {
                    serde_json::Value::Object(values) => !values.is_empty(),
                    value => !value.is_null(),
                };
                if held {
                    after[field] = json!(ERASED);
                }
            }
            let change = Change {
                kind: PERSON_KIND.into(),
                id,
                old: before,
                new: after,
            };
            Ok(((), vec![change]))
        })
    })
    .await?;
    // A person record's evidence is cleared as that record's own, so each
    // merged contact is named by its own ID.
    erased.records.push(ErasedRecord {
        kind: PERSON_KIND.into(),
        id,
        person: Some(id),
    });
    Ok(())
}
/// Erases one contact record's attachments that no hold names.
async fn erase_attachments(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    grant: &Erasure,
    holds: &Holds,
    contact: i64,
    erased: &mut Erased,
) -> Result<()> {
    let files = services()?
        .media
        .erase_attachments(
            tx,
            scope,
            grant,
            attachments_of(&contact.to_string()),
            holds,
        )
        .await
        .map_err(media_error)?;
    for (attachment, hold) in files.held {
        erased
            .kept
            .push(Kept::held(ATTACHMENT_KIND, attachment, hold));
    }
    erased.count(ATTACHMENT_KIND, Action::Deleted, files.erased.len() as i64);
    for file in files.erased {
        for (kind, id) in [(ATTACHMENT_KIND, file.id), (ASSET_KIND, file.asset_id)] {
            erased.records.push(ErasedRecord {
                kind: kind.into(),
                id,
                person: None,
            });
        }
    }
    Ok(())
}

struct People;
static PEOPLE: People = People;
impl Handler for People {
    fn locate<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
        scope: &'a Scope,
        subject: &'a Subject,
    ) -> HandlerFuture<'a, Located> {
        Box::pin(async move {
            let client = tx.client();
            let (emails, phones) = identifiers(subject);
            let row = client
                .query_one(
                    "SELECT count(*) FILTER (WHERE id=ANY($2)), count(*) FILTER (WHERE id<>ALL($2) AND (lower(email)=ANY($3) OR regexp_replace(phone,'[^0-9]','','g')=ANY($4))) \
                     FROM persons WHERE tenant_id=$1",
                    &[&scope.tenant(), &subject.people.ids(), &emails, &phones],
                )
                .await?;
            let mut kinds = vec![KindCount {
                kind: PERSON_KIND.into(),
                by_person: row.get(0),
                by_identifier: row.get(1),
            }];
            let files = services()?;
            let ids = subject.people.keys();
            // Files are counted only when this reader may see them.
            let attachments = async {
                let mut count = 0;
                for id in &ids {
                    count += files
                        .media
                        .count_attachments(client, scope, attachments_of(id))
                        .await
                        .map_err(|error| match error {
                            bilibi_media::Error::Postgres(error) => error.into(),
                            other => media_error(other),
                        })?;
                }
                Ok(count)
            };
            if let Some(count) = optional_locate(tx, attachments).await? {
                kinds.push(KindCount {
                    kind: ATTACHMENT_KIND.into(),
                    by_person: count,
                    by_identifier: 0,
                });
            }
            let documents = async {
                let mut count = 0;
                for id in &ids {
                    count += files
                        .artifacts
                        .subject_documents(client, scope, &FILES, id)
                        .await
                        .map_err(|error| match error {
                            bilibi_artifacts::Error::Sql(error) => error.into(),
                            other => artifact_error(other),
                        })?
                        .len() as i64;
                }
                Ok(count)
            };
            if let Some(count) = optional_locate(tx, documents).await? {
                kinds.push(KindCount {
                    kind: DOCUMENT_KIND.into(),
                    by_person: count,
                    by_identifier: 0,
                });
            }
            Ok(Located {
                kinds,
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
            let contacts = contacts(client, scope, subject, false).await?;
            if contacts.is_empty() {
                return Ok(Exported::default());
            }
            let survivor = subject.people.survivor();
            let (current, merged): (Vec<&Person>, Vec<&Person>) =
                contacts.iter().partition(|contact| contact.id == survivor);
            let files = services()?;
            let (mut attachments, mut documents) = (Vec::new(), Vec::new());
            for id in subject.people.keys() {
                attachments.extend(
                    files
                        .media
                        .disclosed_attachments(client, scope, grant, attachments_of(&id))
                        .await
                        .map_err(media_error)?,
                );
                documents.extend(
                    files
                        .artifacts
                        .disclosed_documents(client, scope, grant, &FILES, &id)
                        .await
                        .map_err(artifact_error)?,
                );
            }
            let mut refs: Vec<FileRef> = attachments
                .iter()
                .map(|a| FileRef {
                    reference: format!("media:{}", a.public_id),
                    name: a
                        .original_filename
                        .clone()
                        .unwrap_or_else(|| a.public_id.clone()),
                    content_type: a
                        .mime_type
                        .clone()
                        .unwrap_or_else(|| "application/octet-stream".into()),
                })
                .collect();
            refs.extend(documents.iter().map(|(company, d)| FileRef {
                reference: format!("artifact:{}:{}", company.get(), d.id),
                name: format!("{}-{}", d.reference.kind, d.id),
                content_type: d.content_type.clone(),
            }));
            Ok(Exported {
                records: json!({
                    "person": current.first().map(|contact| contact.json()),
                    "merged_contacts": merged.iter().map(|contact| contact.json()).collect::<Vec<_>>(),
                    "attachments": attachments.iter().map(|a| json!({
                        "public_id": a.public_id, "filename": a.original_filename, "mime_type": a.mime_type,
                        "size": a.file_size, "state": a.state.as_str(),
                    })).collect::<Vec<_>>(),
                    "documents": documents.iter().map(|(company, d)| json!({
                        "id": d.id, "company_id": company.get(), "kind": d.reference.kind, "content_type": d.content_type,
                    })).collect::<Vec<_>>(),
                }),
                files: refs,
            })
        })
    }
    fn file<'a>(
        &'a self,
        db: &'a mut bilibi_database::Db,
        scope: &'a Scope,
        grant: &'a Disclosure,
        reference: &'a str,
    ) -> HandlerFuture<'a, File> {
        Box::pin(async move {
            grant.check(scope)?;
            let files = services()?;
            // The reference does not say which of the person's records the
            // file is on: a record that does not have it answers `NotFound`.
            let ids = grant.people().keys();
            if let Some(public_id) = reference.strip_prefix("media:") {
                for id in &ids {
                    match files
                        .media
                        .disclosed_attachment(db, scope, grant, attachments_of(id), public_id)
                        .await
                    {
                        Err(bilibi_media::Error::NotFound) => {}
                        found => return found.map_err(media_error),
                    }
                }
                return Err(Error::NotFound);
            }
            let (company, document) = reference
                .strip_prefix("artifact:")
                .and_then(|rest| rest.split_once(':'))
                .ok_or(Error::NotFound)?;
            let company = company
                .parse::<i64>()
                .ok()
                .and_then(|c| OrganisationId::new(c).ok())
                .ok_or(Error::NotFound)?;
            for id in &ids {
                let documents = files
                    .artifacts
                    .disclosed_documents(db.get().await?, scope, grant, &FILES, id)
                    .await
                    .map_err(artifact_error)?;
                if !documents
                    .iter()
                    .any(|(filed, listed)| *filed == company && listed.id == document)
                {
                    continue;
                }
                let (metadata, file) = files
                    .artifacts
                    .for_disclosure(scope, company, &FILES, grant, id)
                    .open(db, document)
                    .await
                    .map_err(artifact_error)?;
                return Ok(File::Stream {
                    content_type: metadata.content_type,
                    len: metadata.byte_size as u64,
                    reader: Box::pin(file),
                });
            }
            Err(Error::NotFound)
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
            let contacts = contacts(tx.sql(), scope, subject, true).await?;
            if contacts.iter().any(|contact| contact.system_key.is_some()) {
                return Err(Error::Forbidden);
            }
            let mut erased = Erased::default();
            let ids: Vec<i64> = contacts.iter().map(|contact| contact.id.get()).collect();
            let held = holds.records(tx.sql(), grant, PERSON_KIND, &ids).await?;
            if ids.iter().any(|id| !held.contains_key(id)) {
                services()?
                    .bulk
                    .erase_exports_in(tx, scope, grant, "core/person.contacts")
                    .await?;
            }
            for old in contacts {
                let id = old.id.get();
                match held.get(&id) {
                    Some(hold) => erased.kept.push(Kept::held(PERSON_KIND, id, *hold)),
                    None => anonymise(tx, scope, old, &mut erased).await?,
                }
                erase_attachments(tx, scope, grant, holds, id, &mut erased).await?;
            }
            Ok(erased)
        })
    }
    fn after_erase<'a>(
        &'a self,
        db: &'a mut bilibi_database::Db,
        scope: &'a Scope,
        subject: &'a Subject,
        grant: &'a Erasure,
        holds: &'a Holds,
        progress: &'a dyn Progress,
    ) -> HandlerFuture<'a, ()> {
        Box::pin(async move {
            grant.check_subject(scope, subject)?;
            let files = services()?;
            files
                .bulk
                .remove_erased_exports(db, scope, grant, "core/person.contacts", progress)
                .await?;
            let ids = subject.people.keys();
            for id in &ids {
                loop {
                    let removal = files
                        .media
                        .remove_erased_bytes(db.get_mut().await?, scope, grant, attachments_of(id))
                        .await
                        .map_err(media_error)?;
                    if !removal.more {
                        break;
                    }
                    if removal.removed == 0 {
                        // Another attempt is removing them now: try again later.
                        return Err(Error::Conflict);
                    }
                }
            }
            let (documents, person_hold) = {
                let client = db.get().await?;
                let mut documents = Vec::new();
                for id in &ids {
                    let of_contact = files
                        .artifacts
                        .erasable_documents(client, scope, grant, &FILES, id)
                        .await
                        .map_err(artifact_error)?;
                    documents.extend(
                        of_contact
                            .into_iter()
                            .map(|(company, document)| (id, company, document)),
                    );
                }
                let person_hold = holds.person_hold(&**client, grant).await?;
                (documents, person_hold)
            };
            for (id, company, document) in documents {
                let kept = |reason, until, hold| Kept {
                    kind: DOCUMENT_KIND.into(),
                    id: document.id.clone(),
                    reason,
                    until,
                    hold,
                };
                let mut step = Erased::default();
                if let Some(hold) = person_hold {
                    step.kept
                        .push(kept(KeptReason::LegalHold, None, Some(hold)));
                    progress.record(db, step).await?;
                    continue;
                }
                match files
                    .artifacts
                    .for_erasure(scope, company, &FILES, grant, id)
                    .delete(db, &document.id)
                    .await
                {
                    Ok(()) => step.count(DOCUMENT_KIND, Action::Deleted, 1),
                    Err(bilibi_artifacts::Error::LegalHold) => {
                        step.kept.push(kept(KeptReason::LegalHold, None, None))
                    }
                    Err(bilibi_artifacts::Error::Retained) => step.kept.push(kept(
                        KeptReason::RetainedUntil,
                        document.retain_until.clone(),
                        None,
                    )),
                    Err(error) => return Err(artifact_error(error)),
                }
                // Saved now: a failure on the next document keeps this one counted.
                progress.record(db, step).await?;
            }
            Ok(())
        })
    }
}

// Media checks a grant against the attachment subject kind, Artifacts against
// the owner ID. Both are "core.person" today, so the second entry changes
// nothing now; each is listed under its own constant so that renaming one does
// not silently stop erasure and disclosure of the other's files.
inventory::submit! { Contribution::new(PERSONAL_DATA, "core/person.people",
Provenance { module: "core/person", source: file!(), line: line!() },
&PersonalData { label: "People (contacts)", kinds: &[PERSON_KIND, ATTACHMENT_KIND, ASSET_KIND], person_subjects: &[ATTACHMENT_SUBJECT, ARTIFACT_OWNER], handler: &PEOPLE }) }
inventory::submit! { Contribution::new(RECORD_KINDS, "core/person.person",
Provenance { module: "core/person", source: file!(), line: line!() },
&RecordKind { kind: PERSON_KIND, fields: &FIELDS, subject_identifier: true, person: true }) }
