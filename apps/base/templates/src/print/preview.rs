use super::PrintContract;
use crate::{Templates, VIEW};
use bilibi_artifacts::{Artifacts, InlineDocument, Operation, Owner, PdfOptions, Reference};
use bilibi_branding::Branding;
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::{
    contributions::{Access, Download as Route, DOWNLOADS as DOWNLOAD_CONSUMER},
    Contribution, RegistryError,
};
use bilibi_party_ids::OrganisationId;
use bilibi_tenancy::{ProofClient, ProofFuture, Scope};
use bilibi_ui::download::{Download, DownloadFuture, DownloadRequest, FileBody};
use std::sync::{Arc, OnceLock};

pub(crate) const DOWNLOADS: &str = "base/templates.downloads";
pub(super) const OWNER: PreviewOwner = PreviewOwner;
static PREVIEWS: OnceLock<Arc<Previews>> = OnceLock::new();

pub(crate) struct Previews {
    pub(crate) templates: Arc<Templates>,
    pub(crate) artifacts: Arc<Artifacts>,
    pub(crate) branding: Arc<Branding>,
    pub(crate) db: Db,
}

pub(crate) fn bind(previews: Arc<Previews>) -> bilibi_module_registry::Result<()> {
    PREVIEWS
        .set(previews)
        .map_err(|_| RegistryError::Service("duplicate print preview service".into()))
}

pub(crate) fn service() -> Result<&'static Previews> {
    PREVIEWS.get().map(Arc::as_ref).ok_or(Error::Internal)
}

pub(super) struct PreviewOwner;

impl Owner for PreviewOwner {
    fn owner_id(&self) -> &'static str {
        "base/templates.print_preview"
    }

    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        _: OrganisationId,
        operation: Operation,
        reference: Option<&'a Reference>,
    ) -> ProofFuture<'a, ()> {
        Box::pin(async move {
            let reference = reference.ok_or(Error::Forbidden)?;
            if !matches!(operation, Operation::Create | Operation::Read)
                || reference.subject != scope.user().to_string()
            {
                return Err(Error::Forbidden);
            }
            let target = match reference.kind.as_str() {
                "workspace" => None,
                id => Some(
                    OrganisationId::try_from(id.parse::<i64>().map_err(|_| Error::Forbidden)?)
                        .map_err(|_| Error::Forbidden)?,
                ),
            };
            service()?
                .templates
                .authorize(client, scope, target, false)
                .await
        })
    }
}

pub(crate) struct StagedPreview {
    company: OrganisationId,
    id: String,
}

impl StagedPreview {
    pub(crate) fn path(&self) -> String {
        format!(
            "/admin/customisations/print-previews/{}/{}",
            self.company.get(),
            self.id
        )
    }
}

impl Previews {
    pub(crate) async fn stage(
        &self,
        scope: &Scope,
        target: Option<OrganisationId>,
        contract: &PrintContract,
        language: &str,
        layout: &str,
    ) -> Result<StagedPreview> {
        let mut client = self.db.try_get_detached("an agent preview may hold a read connection; the temporary artifact needs an independent write").await?;
        let company = scope
            .current_company()
            .ok_or_else(|| Error::refused("Select a company before opening a print preview."))?;
        let reference = Reference {
            subject: scope.user().to_string(),
            kind: target.map_or_else(|| "workspace".into(), |id| id.get().to_string()),
        };
        let document = self.document(&client, contract, language, layout).await?;
        let options = PdfOptions::default()
            .expires_in_days(1)
            .template_version(contract.version);
        let stored = self
            .artifacts
            .for_owner(scope, company, &OWNER)
            .render_inline_document(&mut client, reference, document, &options)
            .await
            .map_err(render_error)?;
        Ok(StagedPreview {
            company,
            id: stored.document.id,
        })
    }

    async fn document(
        &self,
        client: &tokio_postgres::Client,
        contract: &PrintContract,
        language: &str,
        layout: &str,
    ) -> Result<InlineDocument> {
        let accent = self.branding.accent(client).await?;
        contract
            .compile(language, layout)
            .and_then(|compiled| compiled.preview_document(accent))
            .map_err(|problem| Error::refused(problem.to_string()))
    }

    /// One layout's PDF with sample facts, rendered for this request and not kept.
    async fn sample(
        &self,
        client: &tokio_postgres::Client,
        contract: &PrintContract,
        language: &str,
        layout: &str,
    ) -> Result<FileBody> {
        let document = self.document(client, contract, language, layout).await?;
        let bytes = self
            .artifacts
            .print_document(client, document)
            .await
            .map_err(render_error)?;
        Ok(pdf(bytes))
    }

    async fn read(&self, scope: &Scope, company: OrganisationId, id: &str) -> Result<FileBody> {
        let mut client = self.db.get().await?;
        let document = self
            .artifacts
            .for_owner(scope, company, &OWNER)
            .read(&mut client, id)
            .await
            .map_err(|_| Error::NotFound)?;
        Ok(pdf(document.bytes))
    }
}

/// Where the `published` download serves the PDF of one published revision.
pub(crate) fn published_path(revision: i64) -> String {
    format!("/admin/customisations/print-layouts/{revision}/preview")
}

/// Where the `standard` download serves the PDF of a contract's packaged layout.
pub(crate) fn standard_path(key: &str) -> String {
    format!("/admin/customisations/standard-print-layouts/{key}/preview")
}

fn pdf(bytes: Vec<u8>) -> FileBody {
    FileBody::inline(bytes, "application/pdf", "print-preview.pdf")
}

fn render_error(error: bilibi_artifacts::Error) -> Error {
    match error {
        bilibi_artifacts::Error::Database(error) => error,
        _ => Error::refused("The PDF preview could not be rendered."),
    }
}

impl Download<Scope, Error> for Previews {
    fn serve<'a>(&'a self, request: DownloadRequest<'a, Scope>) -> DownloadFuture<'a, Error> {
        Box::pin(async move {
            match request.operation {
                "preview" => {
                    let company = request
                        .path
                        .get("company")
                        .and_then(|id| id.parse::<i64>().ok())
                        .and_then(|id| OrganisationId::try_from(id).ok())
                        .ok_or(Error::NotFound)?;
                    let id = request.path.get("id").ok_or(Error::NotFound)?;
                    self.read(request.scope, company, id).await
                }
                "published" => {
                    let revision = request
                        .path
                        .get("revision")
                        .and_then(|id| id.parse::<i64>().ok())
                        .ok_or(Error::NotFound)?;
                    let client = self.db.get().await?;
                    let (contract, language, layout) = self
                        .templates
                        .print_revision(&**client, request.scope, revision)
                        .await?;
                    self.sample(&client, contract, &language, &layout).await
                }
                "standard" => {
                    let key = request.path.get("key").ok_or(Error::NotFound)?;
                    let contract = self.templates.print_contract(key)?;
                    let client = self.db.get().await?;
                    self.templates
                        .authorize(&**client, request.scope, None, false)
                        .await?;
                    let packaged = contract
                        .packaged(contract.base_language, None)
                        .map_err(|problem| Error::refused(problem.to_string()))?;
                    self.sample(&client, contract, &packaged.language, &packaged.layout)
                        .await
                }
                _ => Err(Error::NotFound),
            }
        })
    }
}

inventory::submit! { Contribution::new(DOWNLOAD_CONSUMER, "base/templates.print-preview", crate::provenance!(), &Route {
    path: "/admin/customisations/print-previews/{company}/{id}", service: DOWNLOADS,
    operation: "preview", access: Access::Capability(VIEW),
}) }

inventory::submit! { Contribution::new(DOWNLOAD_CONSUMER, "base/templates.published-print-preview", crate::provenance!(), &Route {
    path: "/admin/customisations/print-layouts/{revision}/preview", service: DOWNLOADS,
    operation: "published", access: Access::Capability(VIEW),
}) }

inventory::submit! { Contribution::new(DOWNLOAD_CONSUMER, "base/templates.standard-print-preview", crate::provenance!(), &Route {
    path: "/admin/customisations/standard-print-layouts/{key}/preview", service: DOWNLOADS,
    operation: "standard", access: Access::Capability(VIEW),
}) }
