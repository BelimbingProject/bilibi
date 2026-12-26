//! Module vocabulary, tenant settings, Grid tables, Base Records declarations
//! and Bulk Data record-type contributions for `core/knowledge`.
use crate::{
    dashboard, portal_web, web, APPROVE, ARTICLE_RECORD, AUTHOR, CUSTOMER_ASK, DEFAULT_FLOOR,
    MANAGE, MAX_FLOOR, MIN_FLOOR, MODULE, PORTAL_ENABLED, PORTAL_VIEW, PUBLISH,
    PUBLISHING_PRINCIPAL, RELEVANCE_FLOOR, VIEW,
};
use bilibi_authz::{
    authorize_proof, holds_proof, CapabilityDefinition as C, RoleDefinition,
    SystemPrincipalDefinition, VocabularyContribution, VOCABULARY,
};
use bilibi_dashboard::{Size, Widget};
use bilibi_grid::{Field, FieldType, GridContribution, Source, TableDecl};
use bilibi_media::{Subject as MediaSubject, SUBJECTS as MEDIA_SUBJECTS};
use bilibi_module_registry::{
    contributions::{
        Access, CompanyScope, Download, Embed, EmbedContext, Method, PageWrites, Pending, Route,
        DOWNLOADS, EMBEDS, PAGE_WRITES, ROUTES,
    },
    Contribution, Provenance,
};
use bilibi_portal::{PortalMenuVisibility, PORTAL_MENU_VISIBILITY};
use bilibi_records::{Access as RecordAccess, Holder, RecordKind, RecordOwner};
use bilibi_settings::{
    Definition, Editor, ScopeKind, Setting, TenantAdmin, ValueType, DEFINITIONS, TENANT_ADMIN,
};
use bilibi_tenancy::{ProofClient, ProofFuture, ReadClient, Scope};
use serde_json::json;
use std::collections::BTreeSet;

const OWNER_CAPABILITIES: &[&str] = &[VIEW, AUTHOR, PUBLISH, APPROVE, MANAGE];
const STAFF_CAPABILITIES: &[&str] = &[VIEW, AUTHOR, PUBLISH];

macro_rules! provenance {
    () => {
        Provenance {
            module: MODULE,
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! {
    Contribution::new(
        MEDIA_SUBJECTS,
        crate::files::MEDIA_SUBJECT,
        provenance!(),
        &MediaSubject { owner: &crate::files::FILES },
    )
}

inventory::submit! {
    Contribution::new(
        VOCABULARY,
        MODULE,
        provenance!(),
        &VocabularyContribution {
            domains: &["core", "portal"],
            verbs: &["author", "publish", "approve"],
            capabilities: &[
                C::tenant(VIEW).describe("Read knowledge guides, policies and citations"),
                C::tenant(AUTHOR).describe("Draft and update knowledge articles"),
                C::tenant(PUBLISH).describe("Publish approved or unreviewed knowledge articles"),
                C::tenant(APPROVE).describe("Approve submitted knowledge articles"),
                C::tenant(MANAGE).describe("Manage knowledge categories, templates, languages and rules"),
                C::tenant(CUSTOMER_ASK).describe("Ask customer help questions through a bot connection"),
                C::portal(PORTAL_VIEW).describe("Read published customer help articles"),
            ],
            roles: &[
                RoleDefinition {
                    code: "tenant_owner",
                    name: "Tenant Owner",
                    description: "Contributed system role; reconciled explicitly",
                    grant_all: false,
                    capabilities: OWNER_CAPABILITIES,
                },
                RoleDefinition::staff(STAFF_CAPABILITIES),
                RoleDefinition::extension(bilibi_portal::PORTAL_ROLE, &[PORTAL_VIEW]),
            ],
            system_principals: &[SystemPrincipalDefinition {
                name: PUBLISHING_PRINCIPAL,
                capabilities: &[
                    bilibi_schedule::EXECUTE,
                    bilibi_schedule::TENANT_WORK,
                    PUBLISH,
                ],
            }],
        },
    )
}

inventory::submit! {
    Contribution::new(
        DEFINITIONS,
        RELEVANCE_FLOOR,
        provenance!(),
        &Setting::Definition(Definition {
            value_type: ValueType::Integer,
            scopes: &[ScopeKind::Global, ScopeKind::Tenant],
            default: || json!(DEFAULT_FLOOR),
            nullable: false,
            encrypted: false,
            minimum: Some(MIN_FLOOR as f64),
            maximum: Some(MAX_FLOOR as f64),
            validator: None,
            editor: Some(Editor {
                group: "Knowledge",
                label: "Minimum answer match score (%)",
                help: "Lowest passage match score accepted before an AI question returns no answer.",
                capability: None,
                reveal_duration_ms: 5_000,
            }),
        }),
    )
}
inventory::submit! {
    Contribution::new(TENANT_ADMIN, RELEVANCE_FLOOR, provenance!(), &TenantAdmin)
}

inventory::submit! {
    Contribution::new(
        DEFINITIONS,
        PORTAL_ENABLED,
        provenance!(),
        &Setting::Definition(Definition {
            value_type: ValueType::Boolean,
            scopes: &[ScopeKind::Global, ScopeKind::Tenant],
            default: || json!(true),
            nullable: false,
            encrypted: false,
            minimum: None,
            maximum: None,
            validator: None,
            editor: Some(Editor {
                group: "Knowledge",
                label: "Customer help centre",
                help: "Allow signed-in portal customers to read published customer help articles.",
                capability: None,
                reveal_duration_ms: 5_000,
            }),
        }),
    )
}
inventory::submit! {
    Contribution::new(TENANT_ADMIN, PORTAL_ENABLED, provenance!(), &TenantAdmin)
}

static GRID: GridContribution = GridContribution {
    record_fields: &[],
    links: &[],
    tables: &[
        TableDecl::new(
            "core_knowledge_articles",
            "Knowledge articles",
            VIEW,
            Source::tenant(
                "SELECT a.id, a.author_id, a.language, a.parent_article_id, a.parent_number, \
                 a.source_kind, a.source_id, r.id AS revision_id, r.number, r.title, r.summary, \
                 r.audience, r.for_support, r.status, r.category_id, r.verified_at, r.review_due_on, \
                 r.published_at, r.useful_count, r.not_useful_count, r.view_count, r.version, \
                 a.created_at, a.updated_at, r.simple_search_vector \
                 FROM core_knowledge_articles a \
                 JOIN core_knowledge_revisions r \
                   ON r.tenant_id = a.tenant_id \
                  AND r.id = COALESCE(a.published_revision_id, a.active_revision_id) \
                  AND r.deleted_at IS NULL \
                 WHERE a.tenant_id = $1 AND a.deleted_at IS NULL",
            ),
            "id",
            &[
                Field::new("id", "ID", FieldType::Integer).protected(),
                Field::new("author_id", "Author account ID", FieldType::Integer).protected(),
                Field::new("language", "Language", FieldType::String).protected(),
                Field::new("parent_article_id", "Source article ID", FieldType::Integer).protected(),
                Field::new("parent_number", "Source revision", FieldType::Integer).protected(),
                Field::new("source_kind", "Origin record kind", FieldType::String).protected(),
                Field::new("source_id", "Origin record", FieldType::String).protected(),
                Field::new("revision_id", "Revision ID", FieldType::Integer).protected(),
                Field::new("number", "Revision", FieldType::Integer).protected(),
                Field::new("title", "Title", FieldType::String).protected(),
                Field::new("summary", "Summary", FieldType::String).protected(),
                Field::choice("audience", "Audience", &["internal", "partner", "external"]).protected(),
                Field::new("for_support", "Support playbook", FieldType::Boolean).protected(),
                Field::choice("status", "Status", &["draft", "in_review", "approved", "published", "expired"]).protected(),
                Field::new("category_id", "Category ID", FieldType::Integer).protected(),
                Field::new("verified_at", "Last verified", FieldType::DateTime).protected(),
                Field::new("review_due_on", "Review due", FieldType::Date).protected(),
                Field::new("published_at", "Published", FieldType::DateTime).protected(),
                Field::new("useful_count", "Helpful votes", FieldType::Integer).protected(),
                Field::new("not_useful_count", "Unhelpful votes", FieldType::Integer).protected(),
                Field::new("view_count", "Views", FieldType::Integer).protected(),
                Field::new("version", "Version", FieldType::Integer).protected(),
                Field::new("created_at", "Created", FieldType::DateTime).protected(),
                Field::new("updated_at", "Updated", FieldType::DateTime).protected(),
                Field::new("simple_search_vector", "Search terms", FieldType::String).hidden(),
            ],
        )
        .label_field("title")
        .time_field("updated_at")
        .record_types(&[ARTICLE_RECORD])
        .list_address(web::INDEX),
        TableDecl::new(
            "core_knowledge_links",
            "Knowledge article links",
            VIEW,
            Source::tenant(
                "SELECT l.id, l.article_id, l.record_kind, l.record_id, l.linked_by, l.linked_at \
                 FROM core_knowledge_links l \
                 JOIN core_knowledge_articles a \
                   ON a.tenant_id = l.tenant_id AND a.id = l.article_id AND a.deleted_at IS NULL \
                 WHERE l.tenant_id = $1",
            ),
            "id",
            &[
                Field::new("id", "ID", FieldType::Integer).protected(),
                Field::new("article_id", "Article ID", FieldType::Integer).protected(),
                Field::new("record_kind", "Related record kind", FieldType::String).protected(),
                Field::new("record_id", "Related record", FieldType::String).protected(),
                Field::new("linked_by", "Linked by account ID", FieldType::Integer).protected(),
                Field::new("linked_at", "Linked", FieldType::DateTime).protected(),
            ],
        ),
    ],
};
bilibi_grid::contribute!("core/knowledge", "core.knowledge.grid", &GRID);

struct ArticleRecords;
static RECORDS: ArticleRecords = ArticleRecords;

impl RecordOwner for ArticleRecords {
    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: &'a str,
    ) -> ProofFuture<'a, RecordAccess> {
        Box::pin(async move {
            let Ok(article_id) = id.parse::<i64>().ok().filter(|n| *n > 0).ok_or(()) else {
                return Ok(RecordAccess::NotFound);
            };
            let exists = client
                .query_opt(
                    "SELECT 1 FROM core_knowledge_articles \
                     WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
                    &[&scope.tenant(), &article_id],
                )
                .await?
                .is_some();
            if !exists {
                return Ok(RecordAccess::NotFound);
            }
            if authorize_proof(client, scope, VIEW).await.is_ok() {
                Ok(RecordAccess::Readable)
            } else {
                Ok(RecordAccess::Forbidden)
            }
        })
    }

    fn authorize_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        Box::pin(async move {
            if ids.is_empty() {
                return Ok(BTreeSet::new());
            }
            let parsed: Vec<i64> = ids
                .iter()
                .filter_map(|raw| raw.parse::<i64>().ok().filter(|n| *n > 0))
                .collect();
            if parsed.is_empty() || !holds_proof(client, scope, VIEW).await? {
                return Ok(BTreeSet::new());
            }
            let rows = client
                .query(
                    "SELECT id::text FROM core_knowledge_articles \
                     WHERE tenant_id=$1 AND id=ANY($2) AND deleted_at IS NULL",
                    &[&scope.tenant(), &parsed],
                )
                .await?;
            Ok(rows.into_iter().map(|r| r.get(0)).collect())
        })
    }

    fn select_many<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        scope: &'a Scope,
        ids: &'a [String],
    ) -> ProofFuture<'a, BTreeSet<String>> {
        self.authorize_many(client, scope, ids)
    }
}

bilibi_records::declare!(
    "core/knowledge",
    RecordKind::new(ARTICLE_RECORD, "core_knowledge_articles", &RECORDS)
        .singular("article")
        .page("/knowledge/articles/{id}")
        .searches(&["summary", "language"])
);

bilibi_records::holder!(
    "core/knowledge",
    Holder {
        table: "core_knowledge_articles",
        kind_field: "source_kind",
        id_field: "source_id",
    }
);

bilibi_records::holder!(
    "core/knowledge",
    Holder {
        table: "core_knowledge_links",
        kind_field: "record_kind",
        id_field: "record_id",
    }
);

inventory::submit! {
    Contribution::new(
        bilibi_bulk_data::RECORD_TYPES,
        "core/knowledge.articles",
        provenance!(),
        &bilibi_bulk_data::RecordType {
            label: "Knowledge articles",
            table: "core_knowledge_articles",
            path: Some("/knowledge/articles/{id}"),
            id: "id",
            import: Some(bilibi_bulk_data::Import {
                capability: AUTHOR,
                create: "core.knowledge.article.create",
                duplicates: None,
                references: &[],
            }),
            export: Some(bilibi_bulk_data::Export {
                capability: VIEW,
                list: "core.knowledge.article.list",
            }),
            bulk_update: None,
        },
    )
}

bilibi_table_columns::owned_table! { "core/knowledge",
    bilibi_table_columns::OwnedTable::new("core_knowledge_categories")
        .named(bilibi_table_columns::NameSource::Column("name"))
}

static SEARCH: bilibi_search::Searchable = bilibi_search::Searchable::new(
    "core_knowledge_articles",
    "title",
    "simple_search_vector",
    "/knowledge/articles/{id}",
)
.subtitle(&["audience", "language"])
.state("status", &["draft", "expired"])
.updated("updated_at")
.normalized();
bilibi_search::contribute!("core/knowledge", "knowledge.search", &SEARCH);

bilibi_user::declare_staff_assignment!("core/knowledge", bilibi_user::StaffAssignment::new(VIEW));

// Staff routes and one-door sidebar item.
inventory::submit! {
    Contribution::new(
        ROUTES,
        "core/knowledge.list",
        provenance!(),
        &Route {
            company_scope: CompanyScope::Tenant,
            method: Method::Get,
            path: web::INDEX,
            service: web::SERVICE,
            operation: "list",
            access: Access::Capability(VIEW),
            framed: true,
        },
    )
}
inventory::submit! {
    Contribution::new(
        ROUTES,
        "core/knowledge.article",
        provenance!(),
        &Route {
            company_scope: CompanyScope::Tenant,
            method: Method::Get,
            path: "/knowledge/articles/{id}",
            service: web::SERVICE,
            operation: "article",
            access: Access::Capability(VIEW),
            framed: true,
        },
    )
}
inventory::submit! {
    Contribution::new(
        ROUTES,
        "core/knowledge.citation",
        provenance!(),
        &Route {
            company_scope: CompanyScope::Tenant,
            method: Method::Get,
            path: "/knowledge/citations/{article}/{revision}/{start}/{end}",
            service: web::SERVICE,
            operation: "citation",
            access: Access::Capability(VIEW),
            framed: true,
        },
    )
}

bilibi_menu::contribute!(
    "core/knowledge",
    bilibi_menu::MenuItem::page("core.knowledge", "Knowledge", web::INDEX)
        .under("core")
        .icon("book-open")
        .requires(bilibi_menu::Requirement::Capability(VIEW))
        .order(55)
);

// Record-page Knowledge panels: Core Company, Core Contact, and generic Domain records.
macro_rules! record_panel {
    ($id:literal, $slot:literal, $kind:literal, $operation:literal) => {
        inventory::submit! {
            Contribution::new(
                EMBEDS,
                $id,
                provenance!(),
                &Embed {
                    slot: $slot,
                    context: EmbedContext::Record { kind: $kind },
                    service: web::SERVICE,
                    operation: $operation,
                    access: Access::Capability(VIEW),
                },
            )
        }
    };
}
record_panel!(
    "company.knowledge",
    "company.knowledge",
    "core/company",
    "company_panel"
);
record_panel!(
    "person.knowledge",
    "person.activity.knowledge",
    "core/person",
    "person_panel"
);
record_panel!(
    "knowledge.record-knowledge",
    "record.knowledge",
    "*",
    "record_panel"
);

// Staff page writes share the operations available to AI connections.
inventory::submit! {
    Contribution::new(
        PAGE_WRITES,
        "core/knowledge.pages",
        provenance!(),
        &PageWrites {
            service: web::SERVICE,
            contracts: &[
                ("create_article", "core.knowledge.article.create"),
                ("save_field", "core.knowledge.article.save"),
                ("toggle_support", "core.knowledge.article.save"),
                ("save_article", "core.knowledge.article.save"),
                ("upload_files", "core.knowledge.article.save"),
                ("remove_file", "core.knowledge.article.save"),
                ("transition_article", "core.knowledge.article.transition"),
                ("delete_article", "core.knowledge.article.delete"),
                ("rate_article", "core.knowledge.article.rate"),
                ("link_record", "core.knowledge.article.link"),
                ("unlink_record", "core.knowledge.article.unlink"),
                ("localize_article", "core.knowledge.article.localize"),
                ("mark_current", "core.knowledge.localization.mark_current"),
                ("dismiss_gap", "core.knowledge.gap.dismiss"),
                ("save_category", "core.knowledge.category.save"),
                ("delete_category", "core.knowledge.category.delete"),
                ("save_template", "core.knowledge.template.save"),
                ("delete_template", "core.knowledge.template.delete"),
                ("save_language", "core.knowledge.language.save"),
                ("make_base_language", "core.knowledge.language.save"),
                ("remove_language", "core.knowledge.language.remove"),
            ],
            pending: Pending::None,
        },
    )
}

// Six `/dashboard` widgets (preserving existing layout IDs plus unanswered questions).
macro_rules! dash_widget {
    ($id:literal, $label:literal, $embed_id:literal, $slot:literal, $op:literal, $order:literal, $size:expr) => {
        bilibi_dashboard::contribute!(
            "core/knowledge",
            Widget::new($id, $label, $embed_id)
                .order($order)
                .requires(VIEW)
                .refresh(60_000)
                .size($size)
        );
        inventory::submit! {
            Contribution::new(
                EMBEDS,
                $embed_id,
                provenance!(),
                &Embed {
                    slot: $slot,
                    context: EmbedContext::Dashboard,
                    service: dashboard::SERVICE,
                    operation: $op,
                    access: Access::Capability(VIEW),
                },
            )
        }
    };
}
dash_widget!(
    "knowledge-most-useful",
    "Most useful knowledge articles",
    "knowledge.dashboard-most-useful",
    "dashboard.knowledge-most-useful",
    "useful",
    80,
    Size::Small
);
dash_widget!(
    "knowledge-usefulness",
    "Knowledge article usefulness",
    "knowledge.dashboard-usefulness",
    "dashboard.knowledge-usefulness",
    "usefulness",
    81,
    Size::Small
);
dash_widget!(
    "knowledge-other-languages",
    "Knowledge articles in other languages",
    "knowledge.dashboard-other-languages",
    "dashboard.knowledge-other-languages",
    "languages",
    82,
    Size::Small
);
dash_widget!(
    "knowledge-categories",
    "Knowledge categories and articles",
    "knowledge.dashboard-categories",
    "dashboard.knowledge-categories",
    "categories",
    83,
    Size::Small
);
dash_widget!(
    "knowledge-search",
    "Knowledge search",
    "knowledge.dashboard-search",
    "dashboard.knowledge-search",
    "search",
    84,
    Size::Medium
);
dash_widget!(
    "knowledge-unanswered",
    "Unanswered knowledge questions",
    "knowledge.dashboard-unanswered",
    "dashboard.knowledge-unanswered",
    "unanswered",
    85,
    Size::Small
);

// Portal customers do not have staff agent contracts (ADR 16).
inventory::submit! {
    Contribution::new(PAGE_WRITES, portal_web::SERVICE, provenance!(), &PageWrites {
        service: portal_web::SERVICE,
        contracts: &[],
        pending: Pending::HumanOnly {
            events: &["portal_rate", "filters"],
            reason: "Only a signed-in customer can rate help or search it on their own portal account. A search may notify a portal activity hook (ADR 16).",
        },
    })
}

// Signed-in customer portal Help: list, article, attachment download, home search card, and menu visibility.
inventory::submit! {
    Contribution::new(
        ROUTES,
        "core/knowledge.portal-list",
        provenance!(),
        &Route {
            company_scope: CompanyScope::Tenant,
            method: Method::Get,
            path: portal_web::HELP_PATH,
            service: portal_web::SERVICE,
            operation: "list",
            access: Access::Portal(PORTAL_VIEW),
            framed: false,
        },
    )
}
inventory::submit! {
    Contribution::new(
        ROUTES,
        "core/knowledge.portal-article",
        provenance!(),
        &Route {
            company_scope: CompanyScope::Tenant,
            method: Method::Get,
            path: "/portal/help/articles/{id}",
            service: portal_web::SERVICE,
            operation: "article",
            access: Access::Portal(PORTAL_VIEW),
            framed: false,
        },
    )
}
inventory::submit! {
    Contribution::new(
        DOWNLOADS,
        "core/knowledge.portal-file",
        provenance!(),
        &Download {
            path: "/portal/help/articles/{id}/files/{public_id}",
            service: portal_web::FILES_SERVICE,
            operation: "file",
            access: Access::Portal(bilibi_portal::PORTAL_ACCOUNT),
        },
    )
}
inventory::submit! {
    Contribution::new(
        EMBEDS,
        "knowledge.portal-home",
        provenance!(),
        &Embed {
            slot: "portal.home",
            context: EmbedContext::Portal,
            service: portal_web::SERVICE,
            operation: "home_panel",
            access: Access::Portal(PORTAL_VIEW),
        },
    )
}
bilibi_menu::contribute!(
    "core/knowledge",
    bilibi_menu::MenuItem::page(portal_web::MENU_ITEM, "Help", portal_web::HELP_PATH)
        .under(bilibi_menu::PORTAL_ROOT)
        .icon("question-mark-circle")
        .requires(bilibi_menu::Requirement::Capability(PORTAL_VIEW))
        .order(55)
);
inventory::submit! {
    Contribution::new(
        PORTAL_MENU_VISIBILITY,
        "core/knowledge.portal-menu-visibility",
        provenance!(),
        &PortalMenuVisibility {
            item: portal_web::MENU_ITEM,
            check: &portal_web::VISIBILITY,
        },
    )
}
