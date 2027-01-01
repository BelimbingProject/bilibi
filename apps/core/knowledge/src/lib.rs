//! Shared tenant knowledge base (`core/knowledge`, ADR 52): lossless Markdown
//! articles and revisions, synchronous publish-time passage indexing, cited AI
//! Q&A (`ask`, `ask_customer`, `check_citations`), optional company approval on
//! `base/workflow`, cross-module related-record links via `base/records`,
//! private `base/media` attachments, and PII-scrubbed unanswered-question gaps.
mod approval;
mod ask;
mod authoring;
mod categories;
mod citations;
mod contributions;
mod effect;
mod files;
mod gaps;
mod history;
mod links;
mod localizations;
mod operations;
mod operations_admin;
mod operations_schemas;
mod operations_write;
mod passages;
mod personal_data;
mod portal;
mod portal_web;
mod publishing;
mod ratings;
mod readers;
mod store;
mod tags;
mod templates;
mod transitions;
mod web;
mod workflow;

use bilibi_search as _;

pub use ask::{Answer, AskQuery, CustomerAskQuery, Passage, Unanswered};
pub use authoring::{CreateArticleInput, SaveArticleInput, SectionPatch};
pub use categories::{Category, CategoryInput, ManagedCategory, SavedCategory};
pub use citations::{Citation, Cited, CitedStatus, Traced};
pub use effect::{MovedArticles, People, ReadersEffect};
pub use files::ArticleFile;
pub use gaps::{normalize_topic, scrub_pii, Gap, GapInput, GapPage, GapQuery};
pub use links::{LinkWriteGuard, RelatedLink, UnlinkTarget};
pub use localizations::{valid_code, Language, Localization, Localizations};
pub use passages::{extract_sections, outline, replace_section, slugify, SectionOutline};
pub use portal::{
    CustomerArticle, CustomerDiscovery, CustomerQuery, PortalHelpHook, PortalVisibilityHook,
};
pub use ratings::{RatingSummary, UsefulnessSummary};
pub use readers::{CategoryReaders, Reader, ReadersChange};
pub use store::{
    ArticleView, Discovery, Draft, Facets, Revision, Search, SelectedSection, TagFacet,
};
pub use templates::{Template, TemplateInput};
pub use transitions::TransitionInput;

pub use bilibi_records::Reference;

use bilibi_database::{MutationBoundary, Result};
use bilibi_media::Media;
use bilibi_module_registry::{Consumer, Layer, Module, Service};
use bilibi_notifications::NotificationBoundary;
use bilibi_records::Records;
use bilibi_settings::Settings;
use bilibi_tenancy::{Authentication, PartyProofs, Scope};
use bilibi_workflow::Engine as WorkflowEngine;
use std::sync::Arc;
use tokio_postgres::GenericClient;

pub const MODULE: &str = "core/knowledge";
pub const SERVICE: &str = "core/knowledge.articles";
pub(crate) const PUBLISHING_SERVICE: &str = "core/knowledge.publishing";
pub const PUBLISHING_PRINCIPAL: &str = "core-knowledge-publishing";
pub const LINK_WRITE_GUARDS: &str = "core/knowledge.link_write_guards";
pub const PORTAL_HELP_HOOKS: &str = "core/knowledge.portal_help_hooks";
pub const PORTAL_HOOKS: &str = "core/knowledge.portal_hooks";

pub const VIEW: &str = "core.knowledge.view";
pub const AUTHOR: &str = "core.knowledge.author";
pub const PUBLISH: &str = "core.knowledge.publish";
pub const APPROVE: &str = "core.knowledge.approve";
pub const MANAGE: &str = "core.knowledge.manage";
pub const CUSTOMER_ASK: &str = "core.knowledge.customer.view";
pub const PORTAL_VIEW: &str = "portal.knowledge.view";

pub const RELEVANCE_FLOOR: &str = "knowledge.relevance_floor";
pub const PORTAL_ENABLED: &str = "knowledge.portal_enabled";

pub const ARTICLE_RECORD: &str = "core.knowledge.article";
pub const REVISION_RECORD: &str = "core.knowledge.revision";
pub const CATEGORY_RECORD: &str = "core.knowledge.category";
pub const TEMPLATE_RECORD: &str = "core.knowledge.template";
pub const LANGUAGE_RECORD: &str = "core.knowledge.language";
pub const FILE_RECORD: &str = "core.knowledge.file";
pub const LINK_RECORD: &str = "core.knowledge.link";
pub const RATING_RECORD: &str = "core.knowledge.rating";
pub const GAP_RECORD: &str = "core.knowledge.gap";

pub const AUDIENCES: &[&str] = &["internal", "partner", "external"];
pub const DEFAULT_FLOOR: u8 = 60;
pub const MIN_FLOOR: u8 = 20;
pub const MAX_FLOOR: u8 = 100;
pub const DEFAULT_PASSAGES: usize = 5;
pub const MAX_PASSAGES: usize = 10;
pub const PER_ARTICLE_PASSAGES: usize = 2;
pub const MAX_CITED: usize = 20;
pub const MAX_QUESTION_TEXT: usize = 500;
pub const MAX_BODY_CHARS: usize = 32_000;
pub const MAX_SUMMARY_CHARS: usize = 500;
pub const MAX_QUESTIONS: usize = 10;
pub const MAX_TAGS: usize = 20;
pub const MAX_TAG_CHARS: usize = 50;
pub const MAX_FILES: usize = 20;

/// Facade for the shared tenant knowledge base (`core/knowledge.articles`).
pub struct Knowledge {
    pub(crate) boundary: Arc<MutationBoundary>,
    pub(crate) authentication: Arc<Authentication>,
    pub(crate) parties: Arc<PartyProofs>,
    pub(crate) settings: Arc<Settings>,
    pub(crate) media: Arc<Media>,
    pub(crate) records: Arc<Records>,
    pub(crate) workflow: Arc<WorkflowEngine>,
    pub(crate) notifications: Arc<NotificationBoundary>,
    link_write_guards: std::collections::BTreeMap<&'static str, &'static LinkWriteGuard>,
    portal_help_hooks: Vec<(&'static str, &'static PortalHelpHook)>,
    pub(crate) portal_hooks: Vec<&'static PortalVisibilityHook>,
}

impl Knowledge {
    pub(crate) async fn fresh(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        capability: &str,
    ) -> Result<Scope> {
        let fresh = self.authentication.reprove(client, scope).await?;
        bilibi_authz::authorize_key(client, &fresh, capability).await?;
        Ok(fresh)
    }
}

inventory::submit! {
    Consumer::new::<LinkWriteGuard>(LINK_WRITE_GUARDS, MODULE, |_| Ok(()))
}

inventory::submit! {
    Consumer::new::<PortalHelpHook>(PORTAL_HELP_HOOKS, MODULE, |_| Ok(()))
}

inventory::submit! {
    Consumer::new::<PortalVisibilityHook>(PORTAL_HOOKS, MODULE, |entries| {
        for entry in entries {
            entry.get::<PortalVisibilityHook>()?;
        }
        Ok(())
    })
}

inventory::submit! {
    Module {
        id: MODULE,
        layer: Layer::Core,
        dependencies: &[
            "base/agent_api",
            "base/authz",
            "base/bulk_data",
            "base/database",
            "base/datetime",
            "base/grid",
            "base/locale",
            "base/media",
            "base/menu",
            "base/module_registry",
            "base/notifications",
            "base/personal_data",
            "base/principal_directory",
            "base/queue",
            "base/records",
            "base/schedule",
            "base/search",
            "base/settings",
            "base/table_columns",
            "base/tenancy",
            "base/ui",
            "base/workflow",
            "core/company",
            "core/portal",
        ],
        migrations: &[(
            "core-knowledge-001-knowledge",
            include_str!("../migrations/001-knowledge.sql"),
        ),(
            "core-knowledge-002-translation-reviews",
            include_str!("../migrations/002-translation-reviews.sql"),
        ),(
            "core-knowledge-003-help-search",
            include_str!("../migrations/003-help-search.sql"),
        ),(
            "core-knowledge-004-staff-only-files",
            include_str!("../migrations/004-staff-only-files.sql"),
        ),(
            "core-knowledge-005-category-readers",
            include_str!("../migrations/005-category-readers.sql"),
        ),(
            "core-knowledge-006-taken-down-articles",
            include_str!("../migrations/006-taken-down-articles.sql"),
        )],
        services: &[
            Service {
                id: SERVICE,
                factory: |services| {
                    let catalog = bilibi_module_registry::Catalog::discover(&bilibi_module_registry::discover()?)?;
                    let records = services.get::<Records>(bilibi_records::SERVICE)?;
                    let mut link_write_guards = std::collections::BTreeMap::new();
                    for entry in catalog.entries::<LinkWriteGuard>(LINK_WRITE_GUARDS)? {
                        if records.kind(entry.id).is_none() {
                            return Err(bilibi_module_registry::RegistryError::Contribution(
                                format!("Unknown knowledge link guard record kind {}", entry.id),
                            ));
                        }
                        link_write_guards.insert(entry.id, entry.get::<LinkWriteGuard>()?);
                    }
                    let owner = Arc::new(Knowledge {
                        boundary: services.get("base/database.mutations")?,
                        authentication: services.get("base/tenancy.authentication")?,
                        parties: services.get("base/tenancy.parties")?,
                        settings: services.get("base/settings.store")?,
                        media: services.get("base/media.store")?,
                        records,
                        link_write_guards,
                        workflow: services.get(bilibi_workflow::SERVICE)?,
                        notifications: services.get("base/notifications.sink")?,
                        portal_hooks: portal::collect_portal_hooks(&catalog)?,
                        portal_help_hooks: catalog
                            .entries::<PortalHelpHook>(PORTAL_HELP_HOOKS)?
                            .iter()
                            .map(|entry| Ok((entry.id, entry.get::<PortalHelpHook>()?)))
                            .collect::<bilibi_module_registry::Result<_>>()?,
                    });
                    approval::bind(owner.clone())?;
                    operations::bind(owner.clone())?;
                    Ok(owner)
                },
            },
            Service {
                id: PUBLISHING_SERVICE,
                factory: |services| {
                    Ok(Arc::new(bilibi_queue::HandlerService(Arc::new(
                        publishing::Publishing {
                            owner: services.get(SERVICE)?,
                            schedule: services.get("base/schedule.store")?,
                        },
                    ))))
                },
            },
            Service {
                id: web::SERVICE,
                factory: |services| {
                    Ok(Arc::new(bilibi_ui::page::PageService::<
                        Scope,
                        bilibi_database::Error,
                    >(Arc::new(web::Pages::new(services)?))))
                },
            },
            Service {
                id: portal_web::SERVICE,
                factory: |services| {
                    Ok(Arc::new(bilibi_ui::page::PageService::<
                        bilibi_tenancy::PortalScope,
                        bilibi_database::Error,
                    >(Arc::new(portal_web::PortalPages(
                        services.get(SERVICE)?,
                    )))))
                },
            },
            Service {
                id: portal_web::FILES_SERVICE,
                factory: |services| {
                    Ok(Arc::new(bilibi_ui::download::DownloadService::<
                        bilibi_tenancy::PortalScope,
                        bilibi_database::Error,
                        bilibi_media::FileStream,
                    >(Arc::new(portal_web::PortalFiles(
                        services.get(SERVICE)?,
                    )))))
                },
            },
        ],
    }
}
