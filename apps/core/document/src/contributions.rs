use crate::{MODULE, RECORD};
use bilibi_authz::{
    CapabilityDefinition as C, RoleDefinition, StandingGrant, SystemPrincipalDefinition,
    VocabularyContribution, STANDING_GRANTS, VOCABULARY,
};
use bilibi_database::Error;
use bilibi_grid::{Field, FieldType, GridContribution, LinkDecl, LinkKind, Source, TableDecl};
use bilibi_media::{Subject as MediaSubject, SUBJECTS as MEDIA_SUBJECTS};
use bilibi_module_registry::contributions::{
    Access, CompanyScope, Download, Embed, EmbedContext, Method, PageWrites, Pending, Route, Seed,
    SeedAction, SeedMode, DOWNLOADS, EMBEDS, PAGE_WRITES, ROUTES, SEEDS,
};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_picklists::{PickList, Start};
use bilibi_records::{Holder, RecordKind, RecordOwner};
use bilibi_settings::{Definition, Editor, ScopeKind, Setting, Validator, ValueType, DEFINITIONS};
use bilibi_tenancy::{ProofClient, ProofFuture, ReadClient, Scope};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// See metadata for documents with an explicit user grant.
pub const VIEW: &str = "core.document.view";
/// Download files. Separate from seeing a document.
pub const DOWNLOAD: &str = "core.document.download";
/// Create, edit, revise, link and delete the documents the actor may see.
pub const MANAGE: &str = "core.document.manage";
/// Merge duplicate documents into one survivor. A merge also needs the manage
/// and share grants on every document it unites.
pub const MERGE: &str = "core.document.merge";
/// Settle a queued document email `failed` once its job ended without
/// finishing. Only the document monitor principal holds it (a standing grant),
/// and it belongs to no role.
pub const EMAIL_FAIL: &str = "core.document.email.fail";
/// Narrow system authority to settle one held revision after Media's verdict.
pub const SCAN_SETTLE: &str = "core.document.scan.settle";
/// Narrow system authority to discard a file stored but not attached a day
/// later.
pub const DISCARD_SETTLE: &str = "core.document.discard.settle";
/// Narrow system authority to finish deleting a document already marked as
/// deleting: its files, then its metadata.
pub const DELETION_SETTLE: &str = "core.document.deletion.settle";
const CAPABILITIES: &[&str] = &[VIEW, DOWNLOAD, MANAGE, MERGE];

pub const LIST_CATEGORY: &str = "core.document.category";
pub const LIST_SUB_CATEGORY: &str = "core.document.sub_category";
pub const LIST_TYPE: &str = "core.document.type";
pub const LIST_STATUS: &str = "core.document.status";
/// The status a new document takes when the tenant's list has no default.
pub const ACTIVE: &str = "active";
/// The reserved status code written by the expiry sweep when `expires_on` has
/// passed; locked on `core.document.status` so operators may relabel or
/// reorder it without retiring the code.
pub const EXPIRED: &str = "expired";

/// The tenant's upload limit in bytes, never above `artifacts.max_bytes`.
pub const MAX_UPLOAD_BYTES: &str = "core.document.max_upload_bytes";
/// How long a short-lived AI upload link stays valid.
pub const UPLOAD_LINK_MINUTES: &str = "core.document.upload_link_minutes";
/// The file types the tenant accepts, from `FILE_TYPES`.
pub const ALLOWED_TYPES: &str = "core.document.allowed_types";
/// Minimum number of days to keep each newly attached private revision.
pub const RETENTION_DAYS: &str = "core.document.retention_days";
/// Tenant setting that enables expiry-based file retention.
pub const RETENTION_FROM_EXPIRY: &str = "core.document.retention_from_expiry";

macro_rules! provenance {
    () => {
        Provenance {
            module: MODULE,
            source: file!(),
            line: line!(),
        }
    };
}

inventory::submit! { Contribution::new(MEDIA_SUBJECTS, crate::files::MEDIA_SUBJECT, provenance!(), &MediaSubject { owner: &crate::files::FILES }) }
inventory::submit! { Contribution::new(bilibi_events::EVENTS, crate::LINKED, provenance!(), &bilibi_events::EventType { version: 1 }) }
inventory::submit! { Contribution::new(bilibi_events::PERSONAL_EVENTS, crate::LINKED, provenance!(), &bilibi_events::PersonalEvent { person: Some("/person_id"), fields: &["/person_id", "/related/id"] }) }

// `view` and `manage` are the Platform's verbs; the other three are ours.
inventory::submit! { Contribution::new(VOCABULARY, MODULE, provenance!(), &VocabularyContribution {
    domains: &["core"], verbs: &["download", "merge", "fail", "settle"],
    capabilities: &[C::tenant(VIEW), C::tenant(DOWNLOAD), C::tenant(MANAGE), C::tenant(MERGE), C::tenant(EMAIL_FAIL).describe("Mark failed document emails"), C::tenant(SCAN_SETTLE).describe("Record document scan results"), C::tenant(DISCARD_SETTLE).describe("Discard unattached document files"), C::tenant(DELETION_SETTLE).describe("Finish deleting marked documents"), C::portal(crate::PORTAL_VIEW)],
    roles: &[
        RoleDefinition { code: "tenant_owner", name: "Tenant Owner", description: "Contributed system role; reconciled explicitly", grant_all: false, capabilities: CAPABILITIES },
        RoleDefinition::staff(CAPABILITIES),
        // Every invited customer may read what staff shared with them; the
        // share, never the role, decides which documents that is.
        RoleDefinition::extension(bilibi_portal::PORTAL_ROLE, &[crate::PORTAL_VIEW]),
    ],
    system_principals: &[
        SystemPrincipalDefinition { name: crate::email::MONITOR, capabilities: &[EMAIL_FAIL] },
        SystemPrincipalDefinition { name: crate::scan::PRINCIPAL, capabilities: &[SCAN_SETTLE] },
        SystemPrincipalDefinition { name: crate::discard::PRINCIPAL, capabilities: &[DISCARD_SETTLE] },
        SystemPrincipalDefinition { name: crate::deletion::PRINCIPAL, capabilities: &[DELETION_SETTLE] },
    ],
}) }
// Recording that an email request's job is gone is the way out of `queued`: no
// tenant should have to switch it on. A tenant that denies it keeps such a
// request `queued`, as before.
inventory::submit! { Contribution::new(STANDING_GRANTS, crate::email::MONITOR, provenance!(), &StandingGrant { principal: crate::email::MONITOR, capabilities: &[EMAIL_FAIL] }) }
inventory::submit! { Contribution::new(STANDING_GRANTS, crate::scan::PRINCIPAL, provenance!(), &StandingGrant { principal: crate::scan::PRINCIPAL, capabilities: &[SCAN_SETTLE] }) }
// Removing abandoned uploads is housekeeping no tenant has to switch on.
inventory::submit! { Contribution::new(STANDING_GRANTS, crate::discard::PRINCIPAL, provenance!(), &StandingGrant { principal: crate::discard::PRINCIPAL, capabilities: &[DISCARD_SETTLE] }) }
// Finishing a delete a person already confirmed is never switched off.
inventory::submit! { Contribution::new(STANDING_GRANTS, crate::deletion::PRINCIPAL, provenance!(), &StandingGrant { principal: crate::deletion::PRINCIPAL, capabilities: &[DELETION_SETTLE] }) }

// The Documents panel on record pages. Core company and Core person discover
// their panel by record kind and pass `company_id` or `person_id`; neither
// imports us. `kind: "*"` is the panel for a Domain's own record page: it
// renders the `record.documents` slot with the record's `kind` and `id` in
// its path. Each record kind has exactly one Documents panel, so a Domain
// adds none of its own. The reader needs `core.document.view`, and
// `Documents::list` still returns only documents the reader holds an explicit
// grant on: a link to the record never shows a document, and the panel never
// counts hidden ones.
macro_rules! panel {
    ($id:literal, $slot:literal, $kind:literal, $operation:literal) => {
        inventory::submit! { Contribution::new(EMBEDS, $id, provenance!(), &Embed {
            slot: $slot, context: EmbedContext::Record { kind: $kind },
            service: crate::web::SERVICE, operation: $operation,
            access: Access::Capability(VIEW),
        }) }
    };
}
panel!(
    "company.documents",
    "company.documents",
    "core/company",
    "company_panel"
);
panel!(
    "person.documents",
    "person.documents",
    "core/person",
    "person_panel"
);
panel!(
    "document.record-documents",
    "record.documents",
    "*",
    "record_panel"
);

// Operators curate these on the pick-lists page; `active` and `expired` are
// locked because `core/document.expiry` relies on those stable codes.
bilibi_picklists::declare!(
    "core/document",
    PickList::new(
        LIST_STATUS,
        "Document status",
        &[
            Start::new("draft", "Draft"),
            Start::new(ACTIVE, "Active").locked(),
            Start::new(EXPIRED, "Expired")
                .locked()
                .skip_if_full_on_reconcile(),
            Start::new("archived", "Archived"),
        ]
    )
    .default(ACTIVE)
);
bilibi_picklists::declare!(
    "core/document",
    PickList::new(
        LIST_CATEGORY,
        "Document category",
        &[
            Start::new("legal", "Legal"),
            Start::new("sales", "Sales"),
            Start::new("marketing", "Marketing"),
            Start::new("support", "Support"),
            Start::new("quotation", "Quotation"),
            Start::new("invoice", "Invoice"),
            Start::new("purchase_order", "Purchase order"),
            Start::new("contract", "Contract"),
            Start::new("other", "Other"),
        ]
    )
    .default("other")
);
bilibi_picklists::declare!(
    "core/document",
    PickList::new(
        LIST_SUB_CATEGORY,
        "Document sub-category",
        &[
            Start::new("contract", "Contract").under(&["legal"]),
            Start::new("policy", "Policy").under(&["legal"]),
            Start::new("proposal", "Proposal").under(&["sales"]),
            Start::new("quote", "Quote").under(&["sales"]),
            Start::new("brochure", "Brochure").under(&["marketing"]),
            Start::new("guide", "Guide").under(&["support"]),
        ]
    )
    .under(LIST_CATEGORY)
);
bilibi_picklists::declare!(
    "core/document",
    PickList::new(
        LIST_TYPE,
        "Document type",
        &[
            Start::new("agreement", "Agreement"),
            Start::new("non_disclosure", "Non-disclosure agreement"),
            Start::new("brochure", "Brochure"),
            Start::new("form", "Form"),
            Start::new("report", "Report"),
            Start::new("other", "Other"),
        ]
    )
    .default("other")
);
inventory::submit! { Contribution::new(SEEDS, "core/document.picklists", provenance!(), &Seed {
    version: "core-document-picklists-v1", mode: SeedMode::Production,
    action: SeedAction::Service { service: bilibi_picklists::SEEDS_SERVICE, operation: "reconcile" },
}) }
inventory::submit! { Contribution::new(SEEDS, "core/document.picklists-v2", provenance!(), &Seed {
    version: "core-document-picklists-v2", mode: SeedMode::Production,
    action: SeedAction::Service { service: bilibi_picklists::SEEDS_SERVICE, operation: "reconcile-locked:core.document.status" },
}) }
inventory::submit! { Contribution::new(SEEDS, "core/document.picklists-v3", provenance!(), &Seed {
    version: "core-document-picklists-v3", mode: SeedMode::Production,
    action: SeedAction::Service { service: bilibi_picklists::SEEDS_SERVICE, operation: "reconcile" },
}) }
inventory::submit! { Contribution::new(SEEDS, "core/document.picklists-v4", provenance!(), &Seed {
    version: "core-document-picklists-v4", mode: SeedMode::Production,
    action: SeedAction::Service { service: bilibi_picklists::SEEDS_SERVICE, operation: "reconcile-last:core.document.category:other" },
}) }

fn allowed_types() -> Value {
    let mut types: Vec<&str> = crate::FILE_TYPES.iter().map(|(_, t)| *t).collect();
    types.dedup();
    json!(types)
}
fn known_types(value: &Value) -> bool {
    value.as_array().is_some_and(|types| {
        types
            .iter()
            .all(|t| t.as_str().is_some_and(crate::model::known_type))
    })
}
inventory::submit! { Contribution::new(DEFINITIONS, MAX_UPLOAD_BYTES, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: &[ScopeKind::Global, ScopeKind::Tenant], default: || json!(25 * 1024 * 1024),
    nullable: false, encrypted: false, minimum: Some(1.0), maximum: Some(512.0 * 1024.0 * 1024.0), validator: None,
    editor: Some(Editor {
        group: "Documents",
        label: "Largest document file (bytes)",
        help: "The largest file a document revision may have. The server's private document limit still applies.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
})) }
// A single-use link an AI app that cannot hold the bearer token can post a
// file to. Short by default: it is a credential in a URL.
inventory::submit! { Contribution::new(DEFINITIONS, UPLOAD_LINK_MINUTES, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: &[ScopeKind::Global, ScopeKind::Tenant], default: || json!(15),
    nullable: false, encrypted: false, minimum: Some(1.0), maximum: Some(60.0), validator: None,
    editor: Some(Editor {
        group: "Documents",
        label: "Upload link lifetime (minutes)",
        help: "How long a single-use upload link made by an AI app stays valid. It works once.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
})) }
// The tenant's lead time for the expiry reminder, in days.
inventory::submit! { Contribution::new(DEFINITIONS, crate::reminders::REMINDER_DAYS, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: &[ScopeKind::Global, ScopeKind::Tenant], default: || json!(14),
    nullable: false, encrypted: false, minimum: Some(0.0), maximum: Some(365.0), validator: None,
    editor: Some(Editor {
        group: "Documents",
        label: "Days before a document expires to remind",
        help: "How many days before its expiry date a document's reminder task is due. The task is created for the person who sets the date.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
})) }
// Zero keeps each new file until its document is deleted, with no expiry.
// Retention is irreversible, so a new rule applies to future revisions only.
inventory::submit! { Contribution::new(DEFINITIONS, RETENTION_DAYS, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Integer, scopes: &[ScopeKind::Global, ScopeKind::Tenant], default: || json!(0),
    nullable: false, encrypted: false, minimum: Some(0.0), maximum: Some(36500.0), validator: None,
    editor: Some(Editor {
        group: "Documents",
        label: "Keep new document files for (days)",
        help: "Zero keeps each file until its document is deleted. A positive period protects each new private revision from deletion for that many days from attachment, or from the document's expiry date when expiry-anchored retention is enabled. Existing retention can only be extended, even if this setting is lowered later.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
})) }
inventory::submit! { Contribution::new(DEFINITIONS, RETENTION_FROM_EXPIRY, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Boolean, scopes: &[ScopeKind::Tenant], default: || json!(false),
    nullable: false, encrypted: false, minimum: None, maximum: None, validator: None,
    editor: Some(Editor {
        group: "Documents",
        label: "Count file retention from expiry date",
        help: "When enabled and a document has an expiry date, file retention runs for the configured number of days after that expiry date instead of from attachment. Documents without an expiry date still count from attachment. Existing irreversible retention bounds are never shortened.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
})) }
// Tenants add fields to documents without a release (ADR 21).
inventory::submit! { Contribution::new(bilibi_custom_fields::RECORD_TYPES, crate::custom::RECORD_TYPE, provenance!(), &bilibi_custom_fields::RecordType { id: crate::custom::RECORD_TYPE, label: "Documents" }) }
inventory::submit! { Contribution::new(bilibi_bulk_data::CUSTOM_IMPORTS, "core.document.create", provenance!(), &bilibi_bulk_data::CustomImport {
    record_type: crate::custom::RECORD_TYPE, create_field: "custom", update_field: "custom",
}) }
inventory::submit! { Contribution::new(DEFINITIONS, ALLOWED_TYPES, provenance!(), &Setting::Definition(Definition {
    value_type: ValueType::Array, scopes: &[ScopeKind::Global, ScopeKind::Tenant], default: allowed_types,
    nullable: false, encrypted: false, minimum: None, maximum: None,
    validator: Some(Validator { accepts: known_types, message: "Name only file types documents support, such as application/pdf" }),
    editor: Some(Editor {
        group: "Documents",
        label: "Document file types",
        help: "The file types documents accept, as a list of content types.",
        capability: None,
        reveal_duration_ms: 5_000,
    }),
})) }

// Grid and Base Records see only explicit user grants. Workplace grants need
// the live selected-company proof carried by the document facade, which Grid
// does not receive; omitting those rows is safe, while treating membership as
// access would expose restricted documents.
const LIST_PATH: &str = "/documents";

static GRID: GridContribution = GridContribution {
    record_fields: &[],
    tables: &[
        TableDecl::new(
            "documents",
            "Documents",
            VIEW,
            Source::tenant("SELECT d.id,d.company_id,d.name,d.publish_date,d.source,d.external_url,d.category,d.sub_category,d.document_type,d.status,d.expires_on,d.sync_id,d.related_document_id,d.related_revision_id,d.relation,d.revision,d.last_revision_at,COALESCE(d.created_by,0) AS created_by,d.created_by_principal,d.created_at,d.updated_at,d.search_vector,d.custom_fields,d.custom_search_vector FROM core_documents d WHERE d.tenant_id=$1 AND d.deleting_at IS NULL AND EXISTS (SELECT 1 FROM core_document_access a WHERE a.tenant_id=d.tenant_id AND a.document_id=d.id AND a.user_id=$2 AND a.can_view AND (a.expires_at IS NULL OR a.expires_at > now()))"),
            "id",
            &[
                Field::new("id", "ID", FieldType::Integer).protected(),
                Field::new("company_id", "Filing company ID", FieldType::Integer).protected(),
                Field::new("name", "Name", FieldType::String).protected(),
                Field::new("search_vector", "Search terms", FieldType::String).hidden(),
                // The tenant's custom values; Grid adds each active field as `cf_<key>`.
                Field::new("custom_fields", "Custom fields", FieldType::String).hidden(),
                Field::new("custom_search_vector", "Custom search terms", FieldType::String).hidden(),
                Field::new("publish_date", "Publication date", FieldType::Date).protected(),
                Field::choice("source", "Source", &["internal", "external"]).protected(),
                Field::new("external_url", "Link", FieldType::String).protected(),
                Field::new("category", "Category", FieldType::String).picklist(LIST_CATEGORY).protected(),
                Field::new("sub_category", "Sub-category", FieldType::String).picklist(LIST_SUB_CATEGORY).protected(),
                Field::new("document_type", "Type", FieldType::String).picklist(LIST_TYPE).protected(),
                Field::new("status", "Status", FieldType::String).picklist(LIST_STATUS).protected(),
                Field::new("expires_on", "Expiry date", FieldType::Date).protected(),
                Field::new("sync_id", "Integration sync ID", FieldType::String).protected(),
                Field::new("related_document_id", "Related document ID", FieldType::Integer).protected(),
                Field::new("related_revision_id", "Related revision ID", FieldType::Integer).protected(),
                Field::choice("relation", "Relation", &["supersedes", "replaces"]).protected(),
                Field::new("revision", "Revision", FieldType::Integer).protected(),
                Field::new("last_revision_at", "Last revision", FieldType::DateTime).protected(),
                Field::new("created_by", "Created by account ID", FieldType::Integer).protected(),
                Field::new("created_by_principal", "Created by system principal", FieldType::String).hidden(),
                Field::new("created_at", "Created", FieldType::DateTime).protected(),
                Field::new("updated_at", "Updated", FieldType::DateTime).protected(),
            ],
        ).label_field("name").time_field("publish_date").record_types(&[RECORD]).list_address(LIST_PATH),
        TableDecl::new(
            "document_revisions",
            "Document revisions",
            VIEW,
            Source::tenant("SELECT r.id,r.document_id,r.revision,r.name,r.file_name,r.content_type,r.byte_size,r.external_url,r.change_log,r.label,r.replaces_revision_id,r.scan_status,COALESCE(r.created_by,0) AS created_by,r.created_by_principal,r.created_at FROM core_document_revisions r JOIN core_documents d ON d.tenant_id=r.tenant_id AND d.id=r.document_id AND d.deleting_at IS NULL JOIN core_document_access a ON a.tenant_id=r.tenant_id AND a.document_id=r.document_id AND a.user_id=$2 AND a.can_view AND (a.expires_at IS NULL OR a.expires_at > now()) WHERE r.tenant_id=$1"),
            "id",
            &[
                Field::new("id", "ID", FieldType::Integer).protected(),
                Field::new("document_id", "Document ID", FieldType::Integer).protected(),
                Field::new("revision", "Revision", FieldType::Integer).protected(),
                Field::new("name", "Name", FieldType::String).protected(),
                Field::new("file_name", "File name", FieldType::String).protected(),
                Field::new("content_type", "Content type", FieldType::String).protected(),
                Field::new("byte_size", "Size (bytes)", FieldType::Integer).protected(),
                Field::new("external_url", "Link", FieldType::String).protected(),
                Field::new("change_log", "Change log", FieldType::String).protected(),
                Field::new("label", "Revision label", FieldType::String).protected(),
                Field::new("replaces_revision_id", "Replaces revision ID", FieldType::Integer).protected(),
                Field::choice("scan_status", "Scan status", &["not_scanned", "clean", "quarantined"]).protected(),
                Field::new("created_by", "Created by account ID", FieldType::Integer).protected(),
                Field::new("created_by_principal", "Created by system principal", FieldType::String).hidden(),
                Field::new("created_at", "Created", FieldType::DateTime).protected(),
            ],
        ).label_field("name").time_field("created_at").record_types(&[crate::REVISION_RECORD]).list_address(LIST_PATH),
        TableDecl::new(
            "document_links",
            "Document links",
            VIEW,
            Source::tenant("SELECT l.id,l.document_id,l.record_kind,l.record_id,COALESCE(l.linked_by,0) AS linked_by,l.linked_by_principal,l.linked_at FROM core_document_links l JOIN core_documents d ON d.tenant_id=l.tenant_id AND d.id=l.document_id AND d.deleting_at IS NULL JOIN core_document_access a ON a.tenant_id=l.tenant_id AND a.document_id=l.document_id AND a.user_id=$2 AND a.can_view AND (a.expires_at IS NULL OR a.expires_at > now()) WHERE l.tenant_id=$1"),
            "id",
            &[
                Field::new("id", "ID", FieldType::Integer).protected(),
                Field::new("document_id", "Document ID", FieldType::Integer).protected(),
                Field::new("record_kind", "Related record kind", FieldType::String).protected(),
                Field::new("record_id", "Related record", FieldType::String).protected(),
                Field::new("linked_by", "Linked by account ID", FieldType::Integer).protected(),
                Field::new("linked_by_principal", "Linked by system principal", FieldType::String).hidden(),
                Field::new("linked_at", "Linked", FieldType::DateTime).protected(),
            ],
        ).time_field("linked_at"),
    ],
    links: &[
        LinkDecl::on("revisions", "Revisions", LinkKind::Many, "documents", "id", "document_revisions", "document_id"),
        LinkDecl::on("links", "Related records", LinkKind::Many, "documents", "id", "document_links", "document_id"),
    ],
};
bilibi_grid::contribute!("core/document", "core/document.grid", &GRID);
inventory::submit! { Contribution::new(bilibi_custom_fields::GRID_SOURCES, crate::custom::RECORD_TYPE, provenance!(), &bilibi_custom_fields::GridSource { record_type: crate::custom::RECORD_TYPE, table: "documents", column: "custom_fields" }) }

// Other modules may point at a document. The owner checks explicit access.
pub struct DocumentRecords;
pub static RECORDS: DocumentRecords = DocumentRecords;
impl RecordOwner for DocumentRecords {
    fn authorize<'a>(
        &'a self,
        client: &'a dyn ProofClient,
        scope: &'a Scope,
        id: &'a str,
    ) -> ProofFuture<'a, bilibi_records::Access> {
        Box::pin(async move {
            use bilibi_records::Access as A;
            let Some(id) = id.parse::<i64>().ok().filter(|id| *id > 0) else {
                return Ok(A::NotFound);
            };
            match crate::store::filed_proof(client, scope, id).await {
                Ok(()) => Ok(A::Readable),
                Err(Error::NotFound) => Ok(A::NotFound),
                Err(Error::Forbidden) => Ok(A::Forbidden),
                Err(error) => Err(error),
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
            let mut by_id: BTreeMap<i64, Vec<&str>> = BTreeMap::new();
            for raw in ids {
                if let Some(id) = raw.parse::<i64>().ok().filter(|id| *id > 0) {
                    by_id.entry(id).or_default().push(raw.as_str());
                }
            }
            if by_id.is_empty() {
                return Ok(BTreeSet::new());
            }
            let reader = match crate::store::reader(client, scope).await {
                Ok(reader) => reader,
                Err(Error::Forbidden) => return Ok(BTreeSet::new()),
                Err(error) => return Err(error),
            };
            let wanted: Vec<i64> = by_id.keys().copied().collect();
            let mut readable = BTreeSet::new();
            for row in client
                .query(
                    "SELECT d.id FROM core_documents d WHERE d.tenant_id=$1 AND d.id=ANY($2) AND d.deleting_at IS NULL AND EXISTS (SELECT 1 FROM core_document_access a WHERE a.tenant_id=d.tenant_id AND a.document_id=d.id AND a.can_view AND (a.expires_at IS NULL OR a.expires_at > now()) AND a.user_id=$3)",
                    &[&reader.tenant, &wanted, &reader.user],
                )
                .await?
            {
                let id: i64 = row.get(0);
                if let Some(raws) = by_id.get(&id) {
                    readable.extend(raws.iter().map(|raw| (*raw).to_owned()));
                }
            }
            Ok(readable)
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
    "core/document",
    RecordKind::new(RECORD, "documents", &RECORDS).page("/documents/{id}")
);
// The records each document links to, so `referrers` counts documents per
// record.
bilibi_records::holder!(
    "core/document",
    Holder {
        table: "document_links",
        kind_field: "record_kind",
        id_field: "record_id"
    }
);

inventory::submit! { Contribution::new(bilibi_records::DELETION_GUARDS, "core/document.links", provenance!(), &bilibi_records::DeletionGuard {
    is_used: |client, scope, kind, ids| Box::pin(async move {
        Ok(client.query_opt(
            "SELECT 1 FROM core_document_links WHERE tenant_id=$1 AND record_kind=$2 AND record_id=ANY($3) LIMIT 1",
            &[&scope.tenant(), &kind, &ids],
        ).await?.is_some())
    }),
}) }

// The same grant-filtered Grid source governs discovery and record reads.
static SEARCH: bilibi_search::Searchable =
    bilibi_search::Searchable::new("documents", "name", "search_vector", "/documents/{id}")
        .title_trigrams()
        .subtitle(&["category", "publish_date"])
        .updated("updated_at")
        .custom("custom_search_vector")
        .normalized();
bilibi_search::contribute!("core/document", "document.search", &SEARCH);

// Pages: the list and a document's record page.
inventory::submit! { Contribution::new(ROUTES, "core/document.list", provenance!(), &Route {
    company_scope: CompanyScope::Company,
    method: Method::Get, path: LIST_PATH, service: crate::web::SERVICE, operation: "list",
    access: Access::Capability(VIEW), framed: true,
}) }
inventory::submit! { Contribution::new(ROUTES, "core/document.detail", provenance!(), &Route {
    company_scope: CompanyScope::Company,
    method: Method::Get, path: "/documents/{id}", service: crate::web::SERVICE, operation: "detail",
    access: Access::Capability(VIEW), framed: true,
}) }

// Downloads: a revision's file, read through base/artifacts on every
// request, and the list's metadata as CSV.
// The routes open on view so that `Documents::read_file` decides and audits a
// refused download; it requires `core.document.download` itself.
inventory::submit! { Contribution::new(DOWNLOADS, "core/document.file", provenance!(), &Download {
    path: "/documents/{id}/revisions/{revision}/file", service: crate::web::FILES, operation: "file",
    access: Access::Capability(VIEW),
}) }
inventory::submit! { Contribution::new(DOWNLOADS, "core/document.preview", provenance!(), &Download {
    path: "/documents/{id}/revisions/{revision}/preview", service: crate::web::FILES, operation: "preview",
    access: Access::Capability(VIEW),
}) }
inventory::submit! { Contribution::new(DOWNLOADS, "core/document.export", provenance!(), &Download {
    path: "/documents/export.csv", service: crate::web::FILES, operation: "export",
    access: Access::Capability(VIEW),
}) }

// The portal: a customer's list of the documents shared with them, the
// latest file of each, and the same list for a Domain's portal page (the
// `portal.documents` slot, narrowed to the record in its path). The download
// opens on the portal account capability every customer holds, so that
// `Documents::read_shared_file` decides and audits a refusal, as the staff
// download does.
inventory::submit! { Contribution::new(ROUTES, "core/document.portal", provenance!(), &Route {
    company_scope: CompanyScope::Tenant,
    method: Method::Get, path: crate::PORTAL_INDEX, service: crate::web::PORTAL, operation: "portal_list",
    access: Access::Portal(crate::PORTAL_VIEW), framed: false,
}) }
inventory::submit! { Contribution::new(DOWNLOADS, "core/document.portal-file", provenance!(), &Download {
    path: "/portal/documents/{id}/file", service: crate::web::PORTAL_FILES, operation: "portal_file",
    access: Access::Portal(bilibi_portal::PORTAL_ACCOUNT),
}) }
inventory::submit! { Contribution::new(EMBEDS, "document.portal-documents", provenance!(), &Embed {
    slot: "portal.documents", context: EmbedContext::Portal,
    service: crate::web::PORTAL, operation: "portal_panel",
    access: Access::Portal(crate::PORTAL_VIEW),
}) }
bilibi_menu::contribute!(
    "core/document",
    bilibi_menu::MenuItem::page("portal.documents", "Documents", crate::PORTAL_INDEX)
        .under(bilibi_menu::PORTAL_ROOT)
        .icon("document-text")
        .requires(bilibi_menu::Requirement::Capability(crate::PORTAL_VIEW))
        .order(50)
);

bilibi_menu::contribute!(
    "core/document",
    bilibi_menu::MenuItem::page("core.document", "Documents", LIST_PATH)
        .under("core")
        .company_scoped()
        .icon("document-text")
        .requires(bilibi_menu::Requirement::Capability(VIEW))
        .order(50)
);

// Every write on the pages and panels calls the contract agents use (ADR 01).
// Files are the one gap: receiving one stores the bytes with `store_file`,
// and closing a dialog discards the file it stored with `discard_files`.
inventory::submit! { Contribution::new(PAGE_WRITES, "core/document.pages", provenance!(), &PageWrites {
    service: crate::web::SERVICE,
    contracts: &[
        ("create", "core.document.create"),
        ("save_field", "core.document.update"),
        ("save_custom_field", "core.document.update"),
        ("pick_custom_reference", "core.document.update"),
        ("clear_custom_reference", "core.document.update"),
        ("add_revision", "core.document.add_revision"),
        ("link", "core.document.link"),
        ("unlink", "core.document.unlink"),
        ("delete", "core.document.delete"),
        ("share", "core.document.share"),
        ("unshare", "core.document.unshare"),
        ("customer_share", "core.document.customer_share"),
        ("customer_unshare", "core.document.customer_unshare"),
        ("mark", "core.document.mark"),
        ("copy", "core.document.copy"),
        ("merge", "core.document.merge"),
    ],
    pending: Pending::Temporary { events: &["upload", "quick_create", "close_modal", "close_quick"], reason: "Storing a file (upload, Add document) and discarding the one a closed dialog stored take bytes outside a contract; Artifacts bounds contract input at 1 MiB. Agent-supplied files: issue 133.", issue: "https://github.com/BelimbingProject/bilibi/issues/1011" },
}) }
