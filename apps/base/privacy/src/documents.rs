//! The documents a request ends with (ADR 05), stored through `base/artifacts`
//! under the request's company: the access export, an expiring ZIP of every
//! store's records and the files they reference, read only through
//! `Artifacts::read` so every download is audited; and the erasure
//! certificate, a retained A4 PDF listing every store's answer and every
//! record kept, with why and until when. No trail stores an erased value.
use crate::{
    bundle::Bundle,
    holds,
    people::people,
    requests::{RequestView, BOUND},
    runner::Answer,
    Privacy, REQUEST_APPROVE, REQUEST_VIEW,
};
use askama::Template;
use bilibi_artifacts::{HtmlFuture, HtmlOwner, Operation, Owner, PdfOptions, Reference, Retention};
use bilibi_authz::authorize_proof;
use bilibi_database::{Db, Error, MutationTransaction, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_personal_data::{Erasure, File, FileRef, KeptReason, People};
use bilibi_tenancy::{ProofClient, ProofFuture, Scope};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::{Duration, SystemTime};
use tokio_postgres::Client;

/// The stable Artifacts owner ID of request documents.
pub const ARTIFACT_OWNER: &str = "base.privacy";
/// Tenant setting: days an access export stays downloadable.
pub const EXPORT_DAYS: &str = "privacy.export_days";
pub(crate) const EXPORT_DEFAULT: i64 = 30;
/// Tenant setting: years an erasure certificate is kept.
pub const CERTIFICATE_YEARS: &str = "privacy.certificate_years";
pub(crate) const CERTIFICATE_DEFAULT: i64 = 7;
/// Bump when the certificate's layout changes; recorded as provenance.
const CERTIFICATE_TEMPLATE: &str = "privacy-certificate-v3";
/// The Artifacts reference kinds of request documents.
const EXPORT: &str = "export";
const CERTIFICATE: &str = "certificate";

fn request_id(reference: &Reference) -> Result<i64> {
    reference
        .subject
        .strip_prefix("request:")
        .and_then(|id| id.parse::<i64>().ok())
        .filter(|id| *id > 0)
        .ok_or(Error::NotFound)
}

/// Request documents follow the request: reading needs `privacy.request.view`,
/// anything else `privacy.request.approve`, and the request must be one of the
/// actor's tenant filed under the same company. Purging expired exports is the
/// scheduler's maintenance.
pub struct RequestDocuments;
pub static DOCUMENTS: RequestDocuments = RequestDocuments;
impl Owner for RequestDocuments {
    fn owner_id(&self) -> &'static str {
        ARTIFACT_OWNER
    }
    fn lock_for<'a>(
        &'a self,
        tx: &'a MutationTransaction<'_>,
        scope: &'a Scope,
        filed_under: OrganisationId,
        _operation: Operation,
        references: &'a [Reference],
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            let mut ids: Vec<i64> = references
                .iter()
                .filter_map(|reference| request_id(reference).ok())
                .collect();
            ids.sort_unstable();
            ids.dedup();
            if ids.is_empty() {
                return Ok(());
            }
            tx.sql()
                .query(
                    "SELECT 1 FROM base_privacy_requests WHERE tenant_id=$1 AND company_id=$2 AND id=ANY($3) ORDER BY id FOR SHARE",
                    &[&scope.tenant(), &filed_under.get(), &ids],
                )
                .await?;
            Ok(())
        })
    }
    fn authorize<'a>(
        &'a self,
        client: &'a dyn bilibi_tenancy::ReadClient,
        scope: &'a Scope,
        filed_under: OrganisationId,
        operation: Operation,
        reference: Option<&'a Reference>,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            let parties = &BOUND.get().ok_or(Error::Forbidden)?.parties;
            if operation == Operation::Purge
                && reference.is_none()
                && scope.principal() == Some(bilibi_schedule::PRINCIPAL)
            {
                return parties
                    .organisation(client, scope, filed_under)
                    .await
                    .map(|_| ());
            }
            if operation == Operation::Read {
                parties
                    .organisation_name(client, scope, filed_under)
                    .await?
                    .ok_or(Error::NotFound)?;
            } else {
                parties.organisation(client, scope, filed_under).await?;
            }
            let capability = if operation == Operation::Read {
                REQUEST_VIEW
            } else {
                REQUEST_APPROVE
            };
            authorize_proof(client, scope, capability).await?;
            let Some(reference) = reference else {
                return match operation {
                    Operation::Purge => Ok(()),
                    _ => Err(Error::Invalid),
                };
            };
            let id = request_id(reference)?;
            client
                .query_opt(
                    "SELECT 1 FROM base_privacy_requests WHERE tenant_id=$1 AND id=$2 AND company_id=$3",
                    &[&scope.tenant(), &id, &filed_under.get()],
                )
                .await?
                .ok_or(Error::NotFound)?;
            Ok(())
        })
    }
    /// A request's documents belong to the person the request is about, so
    /// an erasure of that person deletes them whichever company they were
    /// filed under.
    fn erasure_subject<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        grant: &'a Erasure,
        subject: &'a str,
    ) -> ProofFuture<'a, bool> {
        Box::pin(async move {
            let (Some(people), Some(id)) = (
                grant.people(),
                subject
                    .strip_prefix("request:")
                    .and_then(|id| id.parse::<i64>().ok())
                    .filter(|id| *id > 0),
            ) else {
                return Ok(false);
            };
            Ok(client
                .query_opt(
                    "SELECT 1 FROM base_privacy_requests WHERE tenant_id=$1 AND id=$2 AND (person_id=ANY($3) OR people && $3)",
                    &[&grant.tenant(), &id, &people.ids()],
                )
                .await?
                .is_some())
        })
    }
}

/// The certificate's facts. Counts, kinds, IDs, reasons and dates only.
#[derive(Debug, Default, Deserialize, Serialize, Template)]
#[template(path = "privacy_certificate.html")]
struct Certificate {
    request: i64,
    person: i64,
    received_at: String,
    received_by: i64,
    verified_by: String,
    approved_at: String,
    approved_by: String,
    stores: Vec<StoreLine>,
    kept: Vec<KeptLine>,
    holds: Vec<HoldLine>,
}
#[derive(Debug, Default, Deserialize, Serialize)]
struct StoreLine {
    label: String,
    state: String,
    anonymised: i64,
    deleted: i64,
    kept: usize,
    deferred: String,
    unconfirmed: i64,
}
#[derive(Debug, Default, Deserialize, Serialize)]
struct KeptLine {
    store: String,
    kind: String,
    id: String,
    reason: String,
    until: String,
}
#[derive(Debug, Default, Deserialize, Serialize)]
struct HoldLine {
    id: i64,
    reason: String,
}
impl HtmlOwner for RequestDocuments {
    fn render_html<'a>(
        &'a self,
        _client: &'a dyn bilibi_tenancy::ReadClient,
        _scope: &'a Scope,
        _company: OrganisationId,
        _reference: &'a Reference,
        data: &'a Value,
    ) -> HtmlFuture<'a> {
        Box::pin(async move {
            let certificate: Certificate = serde_json::from_value(data.clone())
                .map_err(|_| bilibi_artifacts::Error::Invalid)?;
            certificate
                .render()
                .map_err(|_| bilibi_artifacts::Error::Invalid)
        })
    }
}

/// Why a certificate could not be printed, when the operator fixes it in
/// Settings: carried as `Error::Refused(code)` from the render and recorded
/// as the request's `finish_error` (`runner::finish_code`).
pub(crate) const PDF_ENGINE_UNAVAILABLE: &str = "pdf_engine_unavailable";
pub(crate) const PDF_RENDER_TIMED_OUT: &str = "pdf_render_timed_out";
pub(crate) fn render_error(error: bilibi_artifacts::Error) -> Error {
    match error {
        bilibi_artifacts::Error::PdfEngineUnavailable => {
            Error::Refused(PDF_ENGINE_UNAVAILABLE.into())
        }
        bilibi_artifacts::Error::PdfTimeout => Error::Refused(PDF_RENDER_TIMED_OUT.into()),
        error => artifact_error(error),
    }
}
fn artifact_error(error: bilibi_artifacts::Error) -> Error {
    match error {
        bilibi_artifacts::Error::Database(error) => error,
        bilibi_artifacts::Error::NotFound => Error::NotFound,
        bilibi_artifacts::Error::Invalid => Error::Invalid,
        _ => Error::Internal,
    }
}
async fn setting(
    privacy: &Privacy,
    client: &Client,
    scope: &Scope,
    key: &str,
    default: i64,
    max: i64,
) -> Result<i64> {
    Ok(privacy
        .settings
        .get(client, scope, bilibi_settings::Target::Tenant, key)
        .await?
        .value
        .as_i64()
        .filter(|value| (1..=max).contains(value))
        .unwrap_or(default))
}

/// A file name safe inside the bundle: no path, no control characters.
fn bundle_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':') {
                '_'
            } else {
                c
            }
        })
        .take(120)
        .collect();
    let clean = clean.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if clean.is_empty() {
        "file".into()
    } else {
        clean.to_owned()
    }
}

/// Bundles every store's staged export, and the bytes of every file a store
/// listed (read through that store with the request's grant), into one
/// expiring ZIP. A bundle larger than `artifacts.max_bytes` is `Invalid`
/// (`export_too_large` on the request), never a shorter export.
pub(crate) async fn export(
    privacy: &Privacy,
    db: &mut Db,
    scope: &Scope,
    request: &RequestView,
) -> Result<String> {
    let people = people(&**db.get().await?, scope.tenant(), request).await?;
    let grant = privacy
        .issuer
        .disclosure(scope.tenant(), request.id, people);
    let (limit, rows, unmounted) = {
        let client = db.get().await?;
        let limit = privacy
            .settings
            .get_global(&**client, "artifacts.max_bytes")
            .await?
            .as_u64()
            .ok_or(Error::Internal)? as usize;
        let rows = client
            .query(
                "SELECT e.store,e.records,e.files,coalesce((s.result->>'unconfirmed')::bigint,0) FROM base_privacy_request_exports e \
                 LEFT JOIN base_privacy_request_stores s ON s.tenant_id=e.tenant_id AND s.request_id=e.request_id AND s.store=e.store \
                 WHERE e.tenant_id=$1 AND e.request_id=$2 ORDER BY e.store",
                &[&scope.tenant(), &request.id],
            )
            .await?;
        // Stores the request ran in whose module is no longer mounted (#561).
        let unmounted: Vec<String> = client
            .query(
                "SELECT store FROM base_privacy_request_stores WHERE tenant_id=$1 AND request_id=$2 AND state='unmounted' ORDER BY store",
                &[&scope.tenant(), &request.id],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        (limit, rows, unmounted)
    };
    let scratch = privacy.artifacts.scratch_file(db).await;
    let mut zip = Bundle::new(scratch.map_err(artifact_error)?, limit);
    let mut stores = Vec::with_capacity(rows.len());
    for row in rows {
        let store: String = row.get(0);
        let unconfirmed: i64 = row.get(3);
        let Some((key, data)) = privacy.stores.get(&store) else {
            // Read before its module was removed: its records are here, its
            // files can no longer be read through it.
            stores.push(json!({"store": store, "records": row.get::<_, Value>(1), "files": [],
                "unconfirmed_matches": unconfirmed, "note": "This store's module is no longer installed; its files could not be read."}));
            continue;
        };
        let refs: Vec<FileRef> = serde_json::from_value(row.get(2)).map_err(|_| Error::Internal)?;
        let folder = key.replace(['/', '.'], "-");
        let mut files = Vec::with_capacity(refs.len());
        for (index, file) in refs.iter().enumerate() {
            // Listed without bytes: a file that has not cleared its malware
            // check never leaves, and a removed one cannot.
            match data
                .handler
                .file(db, scope, &grant, &file.reference)
                .await?
            {
                File::Withheld(reason) => {
                    files.push(json!({"name": file.name, "withheld": reason.as_str()}));
                }
                read => {
                    let path = format!("files/{folder}/{}-{}", index + 1, bundle_name(&file.name));
                    let content_type = zip.add(&path, read).await?;
                    files.push(
                        json!({"name": file.name, "path": path, "content_type": content_type}),
                    );
                }
            }
        }
        stores.push(json!({"store": key, "label": data.label, "records": row.get::<_, Value>(1), "files": files,
            "unconfirmed_matches": unconfirmed}));
    }
    let generated: String = db
        .get()
        .await?
        .query_one(
            "SELECT to_char(clock_timestamp() AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')",
            &[],
        )
        .await?
        .get(0);
    // `unconfirmed_matches`: records found only by an email or phone given
    // that were not confirmed as the person's, so they are not in the export.
    let bundle = json!({
        "request": request.id, "kind": request.kind.as_str(), "person": request.person.get(),
        "generated_at": generated, "stores": stores, "stores_not_installed": unmounted,
    });
    let json = serde_json::to_vec_pretty(&bundle).map_err(|_| Error::Internal)?;
    let manifest = File::Read {
        content_type: "application/json".into(),
        bytes: json,
    };
    zip.add("export.json", manifest).await?;
    let file = zip.finish()?;
    let days = setting(
        privacy,
        &**db.get().await?,
        scope,
        EXPORT_DAYS,
        EXPORT_DEFAULT,
        365,
    )
    .await?;
    let metadata = privacy
        .artifacts
        .for_owner(scope, request.company, &DOCUMENTS)
        .put_file_expiring(
            db,
            Reference {
                subject: format!("request:{}", request.id),
                kind: EXPORT.into(),
            },
            file,
            "application/zip",
            days,
        )
        .await
        .map_err(artifact_error)?;
    Ok(metadata.id)
}

fn reason_text(reason: KeptReason) -> &'static str {
    match reason {
        KeptReason::LegalHold => "Legal hold",
        KeptReason::RetainedUntil => "Retained record",
        KeptReason::LegalMinimum => "Legal minimum period",
        KeptReason::Shared => "Shared with another party",
        KeptReason::Evidence => "Evidence retained by its owning record",
    }
}

/// Renders (A4) and retains the erasure certificate: each store, its action
/// and counts, every record kept with its reason and end date, the legal
/// holds that kept them, and who received and approved the request. It never
/// shows how the identity was checked.
pub(crate) async fn prepare_certificate(
    privacy: &Privacy,
    client: &mut Client,
    scope: &Scope,
    request: &RequestView,
) -> Result<(
    bilibi_artifacts::PreparedInlineDocument,
    Reference,
    PdfOptions,
    Value,
)> {
    // Printed in UTC, named: the certificate outlives any reader's zone.
    let utc = |at: &str| {
        at.parse::<jiff::Timestamp>().map_or_else(
            |_| at.to_owned(),
            |at| {
                bilibi_datetime::DisplayContext {
                    mode: bilibi_datetime::Mode::Utc,
                    timezone: "UTC".into(),
                    locale: bilibi_locale::FALLBACK,
                }
                .render(
                    at,
                    bilibi_datetime::Format::DateTime,
                    bilibi_datetime::Precision::Minute,
                )
                .utc
            },
        )
    };
    let mut certificate = Certificate {
        request: request.id,
        person: request.person.get(),
        received_at: utc(&request.received_at),
        received_by: request.received_by,
        verified_by: request
            .verified_by
            .map_or_else(|| "-".into(), |id| format!("user {id}")),
        approved_at: request
            .approved_at
            .as_deref()
            .map_or_else(|| "-".into(), utc),
        approved_by: request
            .approved_by
            .map_or_else(|| "-".into(), |id| format!("user {id}")),
        ..Certificate::default()
    };
    let mut hold_ids = Vec::new();
    for store in &request.stores {
        let answer: Answer = store
            .result
            .clone()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| Error::Internal)?
            .unwrap_or_default();
        let count = |action| {
            answer
                .actions
                .iter()
                .filter(|a| a.action == action)
                .map(|a| a.count)
                .sum()
        };
        certificate.stores.push(StoreLine {
            label: store.label.clone(),
            state: match store.state.as_str() {
                "unmounted" => "not asked: no longer installed".into(),
                state => state.into(),
            },
            unconfirmed: answer.unconfirmed,
            anonymised: count(bilibi_personal_data::Action::Anonymised),
            deleted: count(bilibi_personal_data::Action::Deleted),
            kept: answer.kept.len(),
            deferred: answer.deferral.as_ref().map_or_else(
                || "-".into(),
                |d| format!("{} (by {})", d.reason, d.complete_by),
            ),
        });
        for kept in &answer.kept {
            hold_ids.extend(kept.hold);
            certificate.kept.push(KeptLine {
                store: store.label.clone(),
                kind: kept.kind.clone(),
                id: kept.id.clone(),
                reason: reason_text(kept.reason).into(),
                until: kept.until.as_deref().map_or_else(|| "-".into(), utc),
            });
        }
    }
    hold_ids.sort_unstable();
    hold_ids.dedup();
    certificate.holds = holds::reasons(&*client, scope.tenant(), &hold_ids)
        .await?
        .into_iter()
        .map(|(id, reason)| HoldLine { id, reason })
        .collect();
    let years = setting(
        privacy,
        client,
        scope,
        CERTIFICATE_YEARS,
        CERTIFICATE_DEFAULT,
        100,
    )
    .await?;
    let retain_until = SystemTime::now() + Duration::from_secs(years as u64 * 365 * 86_400);
    let data = serde_json::to_value(&certificate).map_err(|_| Error::Internal)?;
    let options = PdfOptions::default()
        .template_version(CERTIFICATE_TEMPLATE)
        .retained(Retention {
            retain_until,
            legal_hold: false,
            reason: Some("Data-subject erasure certificate".into()),
        });
    let owned = privacy
        .artifacts
        .for_owner(scope, request.company, &DOCUMENTS);
    let reference = Reference {
        subject: format!("request:{}", request.id),
        kind: CERTIFICATE.into(),
    };
    let prepared = owned
        .prepare_html(client, &reference, &data, &options)
        .await
        .map_err(render_error)?;
    Ok((prepared, reference, options, data))
}

pub(crate) async fn store_certificate(
    privacy: &Privacy,
    db: &mut Db,
    scope: &Scope,
    request: &RequestView,
    reference: Reference,
    options: PdfOptions,
    bytes: &[u8],
) -> Result<String> {
    let owned = privacy
        .artifacts
        .for_owner(scope, request.company, &DOCUMENTS);
    let rendered = owned
        .persist_unprotected_pdf(db, reference, bytes, &options)
        .await
        .map_err(render_error)?;
    Ok(rendered.document.id)
}

/// Deletes an export built for `request` that was never published, because
/// an erasure of the person overtook it.
pub(crate) async fn discard_export(
    privacy: &Privacy,
    db: &mut Db,
    scope: &Scope,
    request: &RequestView,
    artifact: &str,
) -> Result<()> {
    match privacy
        .artifacts
        .for_owner(scope, request.company, &DOCUMENTS)
        .delete(db, artifact)
        .await
    {
        Ok(()) | Err(bilibi_artifacts::Error::NotFound) => Ok(()),
        Err(error) => Err(artifact_error(error)),
    }
}

/// Deletes every export of every request about the person, under the
/// erasure's grant (an earlier access request may be filed under another
/// company): found by each request's Artifacts subject, so an export stored
/// by a finish attempt that never filed it goes too (#562). Deleting one
/// already deleted is a no-op.
pub(crate) async fn delete_exports(
    privacy: &Privacy,
    db: &mut Db,
    scope: &Scope,
    grant: &Erasure,
    people: &People,
) -> Result<()> {
    let requests: Vec<i64> = db
        .get()
        .await?
        .query(
            "SELECT id FROM base_privacy_requests WHERE tenant_id=$1 AND (person_id=ANY($2) OR people && $2) AND kind<>'erasure' ORDER BY id",
            &[&scope.tenant(), &people.ids()],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    for id in requests {
        let subject = format!("request:{id}");
        let documents = privacy
            .artifacts
            .erasable_documents(&**db.get().await?, scope, grant, &DOCUMENTS, &subject)
            .await
            .map_err(artifact_error)?;
        for (company, metadata) in documents {
            if metadata.reference.kind != EXPORT {
                continue;
            }
            match privacy
                .artifacts
                .for_erasure(scope, company, &DOCUMENTS, grant, &subject)
                .delete(db, &metadata.id)
                .await
            {
                Ok(()) | Err(bilibi_artifacts::Error::NotFound) => {}
                Err(error) => return Err(artifact_error(error)),
            }
        }
    }
    Ok(())
}

/// The request's live documents of `kind`, filed on it or not.
async fn request_documents(
    privacy: &Privacy,
    client: &Client,
    scope: &Scope,
    request: &RequestView,
    kind: &str,
) -> Result<Vec<(OrganisationId, String)>> {
    Ok(privacy
        .artifacts
        .subject_documents(
            client,
            scope,
            &DOCUMENTS,
            &format!("request:{}", request.id),
        )
        .await
        .map_err(artifact_error)?
        .into_iter()
        .filter(|(_, metadata)| metadata.reference.kind == kind)
        .map(|(company, metadata)| (company, metadata.id))
        .collect())
}

/// The request's live export documents, filed on it or not.
pub(crate) async fn live_exports(
    privacy: &Privacy,
    client: &Client,
    scope: &Scope,
    request: &RequestView,
) -> Result<Vec<(OrganisationId, String)>> {
    request_documents(privacy, client, scope, request, EXPORT).await
}

/// Deletes every live export of `request` other than `keep`.
pub(crate) async fn delete_unfiled_exports_except(
    privacy: &Privacy,
    db: &mut Db,
    scope: &Scope,
    request: &RequestView,
    keep: &str,
) -> Result<()> {
    let docs = request_documents(privacy, &**db.get().await?, scope, request, EXPORT).await?;
    for (company, artifact) in docs {
        if artifact == keep {
            continue;
        }
        match privacy
            .artifacts
            .for_owner(scope, company, &DOCUMENTS)
            .delete(db, &artifact)
            .await
        {
            Ok(()) | Err(bilibi_artifacts::Error::NotFound) => {}
            Err(error) => return Err(artifact_error(error)),
        }
    }
    Ok(())
}

/// A certificate an earlier finish attempt of `request` rendered and never
/// filed: retained, so it is filed instead of rendering another.
pub(crate) async fn unfiled_certificate(
    privacy: &Privacy,
    client: &Client,
    scope: &Scope,
    request: &RequestView,
) -> Result<Option<String>> {
    Ok(
        request_documents(privacy, client, scope, request, CERTIFICATE)
            .await?
            .into_iter()
            .next()
            .map(|(_, id)| id),
    )
}

/// Removes the tenant's expired exports, company by company, as the
/// scheduler; a document that will not go stays for the next run. Every
/// company any access request was filed under, so an export no request
/// references any more still expires (#562).
pub(crate) async fn purge_exports(privacy: &Privacy, db: &mut Db, scope: &Scope) -> Result<bool> {
    let companies: Vec<i64> = db
        .get()
        .await?
        .query(
            "SELECT DISTINCT company_id FROM base_privacy_requests WHERE tenant_id=$1 AND kind<>'erasure' ORDER BY company_id",
            &[&scope.tenant()],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let mut failed = false;
    for company in companies {
        let company = OrganisationId::new(company).map_err(|_| Error::Internal)?;
        match privacy
            .artifacts
            .for_owner(scope, company, &DOCUMENTS)
            .purge_expired(db)
            .await
        {
            Ok(report) => failed |= !report.failed.is_empty(),
            Err(_) => failed = true,
        }
    }
    Ok(!failed)
}

/// Outcome when reading a request's export package or certificate within an inline size cap.
pub(crate) enum RequestDocumentError {
    TooLarge { max_bytes: usize, byte_size: i64 },
    Backend(Error),
}
impl From<Error> for RequestDocumentError {
    fn from(error: Error) -> Self {
        Self::Backend(error)
    }
}

impl Privacy {
    /// The request's export bundle or certificate, read through Artifacts so the
    /// download is audited. Returns the content type, bytes and file name. A
    /// reader who sees any personal field masked or withheld must give a reason
    /// and hold `privacy.field.reveal` to download an export, which is
    /// recorded like a reveal.
    pub async fn request_document(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        reason: Option<&str>,
    ) -> Result<(String, Vec<u8>, String)> {
        self.request_document_bounded(db, scope, id, reason, None)
            .await
            .map(|(content_type, bytes, name, _)| (content_type, bytes, name))
            .map_err(|error| match error {
                RequestDocumentError::TooLarge { .. } => Error::Invalid,
                RequestDocumentError::Backend(error) => error,
            })
    }

    /// [`request_document`](Self::request_document) bounded to `max_bytes` for
    /// inline reads (such as AI Connect), returning `(content_type, bytes, file_name, sha256)`.
    pub(crate) async fn request_document_within(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        reason: Option<&str>,
        max_bytes: usize,
    ) -> std::result::Result<(String, Vec<u8>, String, String), RequestDocumentError> {
        self.request_document_bounded(db, scope, id, reason, Some(max_bytes))
            .await
    }

    async fn request_document_bounded(
        &self,
        db: &mut Db,
        scope: &Scope,
        id: i64,
        reason: Option<&str>,
        max_bytes: Option<usize>,
    ) -> std::result::Result<(String, Vec<u8>, String, String), RequestDocumentError> {
        let (company, artifact, name, reveal) = {
            let client = db.get().await.map_err(Error::from)?;
            let request = self.request(&**client, scope, id).await?;
            // An export's reveal is checked before its bytes are read and recorded
            // once they are, before they are returned.
            let (artifact, name, reveal) =
                match (&request.export_artifact, &request.certificate_artifact) {
                    (Some(artifact), _) => (
                        artifact.clone(),
                        format!("privacy-request-{id}-export.zip"),
                        self.check_export_reveal(&**client, scope, id, reason)
                            .await?,
                    ),
                    (None, Some(artifact)) => (
                        artifact.clone(),
                        format!("privacy-request-{id}-certificate.pdf"),
                        None,
                    ),
                    (None, None) => return Err(Error::NotFound.into()),
                };
            (request.company, artifact, name, reveal)
        };
        let owned = self.artifacts.for_owner(scope, company, &DOCUMENTS);
        let document = match max_bytes {
            Some(limit) => owned.read_within(db, &artifact, limit).await,
            None => owned.read(db, &artifact).await,
        }
        .map_err(|error| match error {
            bilibi_artifacts::Error::TooLarge {
                max_bytes,
                byte_size,
            } => RequestDocumentError::TooLarge {
                max_bytes,
                byte_size,
            },
            other => RequestDocumentError::Backend(artifact_error(other)),
        })?;
        if let Some(reveal) = reveal {
            self.record_export_reveal(db.get_mut().await.map_err(Error::from)?, scope, reveal)
                .await?;
        }
        Ok((
            document.metadata.content_type,
            document.bytes,
            name,
            document.metadata.sha256,
        ))
    }
}
