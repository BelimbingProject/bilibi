use bilibi_authz::{CapabilityDefinition as C, RoleDefinition, VocabularyContribution, VOCABULARY};
use bilibi_grid::{Field, FieldType, GridContribution, LinkDecl, LinkKind, Source, TableDecl};
use bilibi_module_registry::{Contribution, Provenance};

pub const LIST: &str = "admin.affiliation.list";
pub const VIEW: &str = "admin.affiliation.view";
pub const CREATE: &str = "admin.affiliation.create";
pub const UPDATE: &str = "admin.affiliation.update";
pub const UNLINK: &str = "admin.affiliation.unlink";
pub const PROVE: &str = "admin.affiliation.prove";
/// Import affiliations from CSV (`base/bulk_data`); each row still needs the
/// create capability, and reading the contacts it names.
pub const IMPORT: &str = "admin.affiliation.import";
pub const CAPS: &[&str] = &[LIST, VIEW, CREATE, UPDATE, UNLINK, PROVE, IMPORT];
/// What Sales and Supply chain need to keep a company's contacts.
const EDITOR: &[&str] = &[LIST, VIEW, CREATE, UPDATE, UNLINK];
const fn role(
    code: &'static str,
    name: &'static str,
    capabilities: &'static [&'static str],
) -> RoleDefinition {
    RoleDefinition {
        code,
        name,
        description: "Contributed system role; reconciled explicitly",
        grant_all: false,
        capabilities,
    }
}
inventory::submit! { Contribution::new(VOCABULARY, "core/affiliation", Provenance { module: "core/affiliation", source: file!(), line: line!() }, &VocabularyContribution {
    domains: &[], verbs: &["unlink", "prove"],
    capabilities: &[C::tenant(LIST), C::tenant(VIEW), C::tenant(CREATE), C::tenant(UPDATE), C::tenant(UNLINK), C::tenant(PROVE), C::tenant(IMPORT)],
    // Imports are under Administration.
    roles: &[role("tenant_owner", "Tenant Owner", CAPS), RoleDefinition::extension("hr", &[LIST, VIEW, CREATE, UPDATE, PROVE]), RoleDefinition::extension(bilibi_company::SALES_ROLE, EDITOR), RoleDefinition::extension(bilibi_company::SUPPLY_CHAIN_ROLE, EDITOR)],
    system_principals: &[],
}) }
inventory::submit! { Contribution::new(bilibi_authz::ORDINARY_JOBS, "core/affiliation", Provenance { module: "core/affiliation", source: file!(), line: line!() },
    &bilibi_authz::OrdinaryJobs(&[bilibi_company::SALES_ROLE, bilibi_company::SUPPLY_CHAIN_ROLE]),
) }

// Affiliations import from CSV through `core.affiliation.create` (issue 133).
// The contact is a row of an earlier contacts import, by its source key, or
// is found by email; the organisation is a column of company ids, one fixed
// company, or the `company` column of names or registration numbers.
inventory::submit! { Contribution::new(bilibi_bulk_data::RECORD_TYPES, "core/affiliation.affiliations", Provenance { module: "core/affiliation", source: file!(), line: line!() }, &bilibi_bulk_data::RecordType {
    label: "Affiliations", table: "person_affiliations", path: None,
    id: "id", import: Some(bilibi_bulk_data::Import {
        capability: IMPORT, create: "core.affiliation.create", duplicates: None,
        references: &[bilibi_bulk_data::Reference {
            field: "person_id",
            parent: Some("core/person.contacts"),
            lookup: Some(bilibi_bulk_data::Lookup { read: "core.person.duplicates", by: "email", noun: "contact" }),
        }],
    }),
    export: None,
    bulk_update: None,
}) }
inventory::submit! { Contribution::new(bilibi_bulk_data::IMPORT_UNDO, "core/affiliation.affiliations", Provenance { module: "core/affiliation", source: file!(), line: line!() }, &bilibi_bulk_data::ImportUndo {
    delete: "core.affiliation.import.undo", delete_id: "affiliation_id", delete_version: "version", created_version: "version",
}) }

// Work contacts share the same masking path as API results and audit evidence.
static GRID: GridContribution = GridContribution {
    record_fields: &[bilibi_grid::RecordFields { table: "persons", fields: crate::web::fields::ALL }],
    tables: &[TableDecl::new("person_affiliations", "Affiliations", LIST,
        Source::tenant("SELECT id,person_id,organisation_id,title,work_email,work_phone,effective_from,effective_to,unlinked_at,version,created_at,updated_at FROM person_affiliations WHERE tenant_id=$1"), "id", &[
            Field::new("id", "ID", FieldType::Integer).protected(),
            Field::new("person_id", "Person", FieldType::Integer).protected(),
            Field::record(crate::web::fields::ORGANISATION_ID).protected(),
            Field::record(crate::web::fields::TITLE).protected(),
            Field::record(crate::web::fields::WORK_EMAIL),
            Field::record(crate::web::fields::WORK_PHONE),
            Field::record(crate::web::fields::EFFECTIVE_FROM).protected(),
            Field::record(crate::web::fields::EFFECTIVE_TO).protected(),
            Field::new("unlinked_at", "Unlinked", FieldType::DateTime).protected(),
            Field::new("version", "Version", FieldType::Integer).protected(),
            Field::new("created_at", "Created", FieldType::DateTime).protected(),
            Field::new("updated_at", "Updated", FieldType::DateTime).protected(),
        ]).time_field("created_at").record_types(&["affiliation"])], links: &[
        // Contacts work details, owned here rather than by Person.
        // Current affiliations only, each on its company's day.
        LinkDecl::edge("work", "Work", LinkKind::Many, "persons", "person_affiliations",
            Source::tenant(concat!(
                "SELECT person_id AS from_key,id AS to_key FROM person_affiliations WHERE tenant_id=$1 AND unlinked_at IS NULL AND ",
                in_effect!("")
            ))),
        LinkDecl::on("company", "Company", LinkKind::One, "person_affiliations", "organisation_id", "companies", "id"),
    ],
};
bilibi_grid::contribute!("core/affiliation", "affiliation.grid", &GRID);
